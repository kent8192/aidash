//! Translates `aidash_domain::collections` filters, sorts, groupings, and
//! aggregates into parameterized Reinhardt `JsonKeyPath` ORM queries (#1655).
//!
//! No raw SQL is constructed here.
use super::models::RecordRow;
use crate::{Error, Result};
use aidash_domain::collections::{
	AggregateOp, AggregateSpec, FieldCondition, FieldPath, FieldValueType, FilterExpr, GroupBySpec,
	LookupOp, SortDirection, SortSpec, extract_path,
};
use chrono::{DateTime, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::{
	Model, QuerySet,
	aggregation::{AggregateDateTime, AggregateValue},
	connection::QueryRow,
	func,
	query::{FilterCondition, QueryFilterInput},
	query_fields::{
		AggregateKind, JsonKeyPath, LabeledExpression, OrderedExpression, TypedExpression,
	},
};
use serde_json::{Map, Value, json};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use uuid::Uuid;

fn framework(error: impl Into<reinhardt::core::exception::Error>) -> Error {
	Error::from(error.into())
}

/// Builds a `JsonKeyPath<RecordRow>` rooted at `RecordRow::field_data()`.
pub(crate) fn json_key_path(path: &FieldPath) -> Result<JsonKeyPath<RecordRow>> {
	let (first, rest) = path
		.segments()
		.split_first()
		.ok_or_else(|| Error::Invalid("field path must not be empty".into()))?;
	let mut key = RecordRow::field_data().key(first.as_str());
	for segment in rest {
		key = key.key(segment.as_str());
	}
	Ok(key)
}

/// Base queryset scoped to `(tenant, node, collection_id)` and live records unless requested.
pub(crate) fn base_queryset(
	tenant: &str,
	node: &str,
	collection_id: Uuid,
	include_deleted: bool,
) -> QuerySet<RecordRow> {
	let mut qs = RecordRow::objects()
		.filter(RecordRow::field_tenant().eq(tenant.to_owned()))
		.filter(RecordRow::field_node().eq(node.to_owned()))
		.filter(RecordRow::field_collection_id().eq(collection_id));
	if !include_deleted {
		qs = qs.filter(RecordRow::field_deleted_at().is_null());
	}
	qs
}

/// Compiles a validated [`FilterExpr`] into a Reinhardt [`FilterCondition`]
/// preserving two-valued boolean semantics under `NOT` (matching `matches_filter`).
pub(crate) fn compile_filter(filter: &FilterExpr) -> Result<FilterCondition> {
	filter.validate()?;
	compile_filter_inner(filter, false)
}

fn compile_filter_inner(filter: &FilterExpr, negated: bool) -> Result<FilterCondition> {
	match filter {
		FilterExpr::And(exprs) => {
			if exprs.is_empty() {
				return Ok(if negated {
					FilterCondition::or(vec![])
				} else {
					FilterCondition::and(vec![])
				});
			}
			let compiled = exprs
				.iter()
				.map(|expr| compile_filter_inner(expr, negated))
				.collect::<Result<Vec<_>>>()?;
			Ok(if negated {
				FilterCondition::or(compiled)
			} else {
				FilterCondition::and(compiled)
			})
		}
		FilterExpr::Or(exprs) => {
			if exprs.is_empty() {
				return Ok(if negated {
					FilterCondition::and(vec![])
				} else {
					FilterCondition::or(vec![])
				});
			}
			let compiled = exprs
				.iter()
				.map(|expr| compile_filter_inner(expr, negated))
				.collect::<Result<Vec<_>>>()?;
			Ok(if negated {
				FilterCondition::and(compiled)
			} else {
				FilterCondition::or(compiled)
			})
		}
		FilterExpr::Not(inner) => compile_filter_inner(inner, !negated),
		FilterExpr::Condition(cond) => compile_condition(cond, negated),
	}
}

fn compile_null_check(field: &FieldPath, is_null: bool) -> Result<FilterCondition> {
	let exists = json_key_path(field)?.exists().into_filter_condition();
	let is_json_null = json_key_path(field)?.is_json_null().into_filter_condition();
	if is_null {
		// Missing key OR explicit JSON null.
		Ok(FilterCondition::or(vec![
			FilterCondition::not(exists),
			is_json_null,
		]))
	} else {
		// Present AND not JSON null.
		Ok(FilterCondition::and(vec![
			exists,
			FilterCondition::not(is_json_null),
		]))
	}
}

fn parse_f64(value: &Value, field: &FieldPath) -> Result<f64> {
	value
		.as_f64()
		.filter(|n| n.is_finite())
		.ok_or_else(|| Error::Invalid(format!("field '{}' expects a finite number", field)))
}

fn parse_i64(value: &Value, field: &FieldPath) -> Result<i64> {
	value
		.as_i64()
		.ok_or_else(|| Error::Invalid(format!("field '{}' expects an integer", field)))
}

fn parse_bool(value: &Value, field: &FieldPath) -> Result<bool> {
	value
		.as_bool()
		.ok_or_else(|| Error::Invalid(format!("field '{}' expects a boolean", field)))
}

fn parse_text(value: &Value, field: &FieldPath) -> Result<String> {
	value
		.as_str()
		.map(str::to_owned)
		.ok_or_else(|| Error::Invalid(format!("field '{}' expects a string", field)))
}

fn parse_datetime(value: &Value, field: &FieldPath) -> Result<DateTime<Utc>> {
	let text = value
		.as_str()
		.ok_or_else(|| Error::Invalid(format!("field '{}' expects an RFC 3339 datetime", field)))?;
	DateTime::parse_from_rfc3339(text)
		.map(|dt| dt.with_timezone(&Utc))
		.map_err(|_| {
			Error::Invalid(format!(
				"field '{}' expects a valid RFC 3339 datetime",
				field
			))
		})
}

fn wrap_negated(
	pred: FilterCondition,
	sql_is_null: FilterCondition,
	negated: bool,
) -> FilterCondition {
	if negated {
		// Two-valued negation: missing/null/type-mismatched rows fail the positive
		// predicate in `matches_filter`, so they satisfy its negation.
		FilterCondition::or(vec![sql_is_null, FilterCondition::not(pred)])
	} else {
		pred
	}
}

fn compile_condition(cond: &FieldCondition, negated: bool) -> Result<FilterCondition> {
	match cond.op {
		LookupOp::IsNull => return compile_null_check(&cond.field, !negated),
		LookupOp::IsNotNull => return compile_null_check(&cond.field, negated),
		_ => {}
	}
	let value_type = cond.value_type.ok_or_else(|| {
		Error::Invalid(format!(
			"lookup '{}' requires an explicit value_type",
			cond.op
		))
	})?;

	match value_type {
		FieldValueType::Text => compile_text_condition(cond, negated),
		FieldValueType::Number => compile_number_condition(cond, negated),
		FieldValueType::Integer => compile_integer_condition(cond, negated),
		FieldValueType::Boolean => compile_bool_condition(cond, negated),
		FieldValueType::Datetime => compile_datetime_condition(cond, negated),
	}
}

fn compile_text_condition(cond: &FieldCondition, negated: bool) -> Result<FilterCondition> {
	let expr = json_key_path(&cond.field)?.as_text();
	if cond.op == LookupOp::NotIn && cond.values.as_ref().is_some_and(Vec::is_empty) {
		return Ok(if negated {
			expr.is_null().into_filter_condition()
		} else {
			expr.is_not_null().into_filter_condition()
		});
	}
	let pred = match cond.op {
		LookupOp::Exact => expr
			.clone()
			.eq(parse_text(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::IExact => expr
			.clone()
			.iexact(parse_text(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::Ne => expr
			.clone()
			.ne(parse_text(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::Contains => expr
			.clone()
			.contains(parse_text(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::IContains => expr
			.clone()
			.icontains(parse_text(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::StartsWith => expr
			.clone()
			.startswith(parse_text(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::IStartsWith => expr
			.clone()
			.istartswith(parse_text(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::EndsWith => expr
			.clone()
			.endswith(parse_text(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::IEndsWith => expr
			.clone()
			.iendswith(parse_text(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::Regex => expr
			.clone()
			.regex(parse_text(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::IRegex => expr
			.clone()
			.iregex(parse_text(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::Gt => expr
			.clone()
			.gt(parse_text(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::Gte => expr
			.clone()
			.gte(parse_text(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::Lt => expr
			.clone()
			.lt(parse_text(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::Lte => expr
			.clone()
			.lte(parse_text(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::Range => {
			let (lo, hi) = req_range(cond)?;
			expr.clone()
				.range(parse_text(lo, &cond.field)?, parse_text(hi, &cond.field)?)
				.into_filter_condition()
		}
		LookupOp::In => {
			let vals = req_values(cond)?
				.iter()
				.map(|v| parse_text(v, &cond.field))
				.collect::<Result<Vec<_>>>()?;
			expr.clone().is_in(vals).into_filter_condition()
		}
		LookupOp::NotIn => {
			let vals = req_values(cond)?
				.iter()
				.map(|v| parse_text(v, &cond.field))
				.collect::<Result<Vec<_>>>()?;
			expr.clone().not_in(vals).into_filter_condition()
		}
		LookupOp::IsNull | LookupOp::IsNotNull => unreachable!(),
	};
	Ok(wrap_negated(
		pred,
		expr.is_null().into_filter_condition(),
		negated,
	))
}

fn compile_number_condition(cond: &FieldCondition, negated: bool) -> Result<FilterCondition> {
	let expr = json_key_path(&cond.field)?.as_f64();
	if cond.op == LookupOp::NotIn && cond.values.as_ref().is_some_and(Vec::is_empty) {
		return Ok(if negated {
			expr.is_null().into_filter_condition()
		} else {
			expr.is_not_null().into_filter_condition()
		});
	}
	let pred = match cond.op {
		LookupOp::Exact => expr
			.clone()
			.eq(parse_f64(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::Ne => expr
			.clone()
			.ne(parse_f64(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::Gt => expr
			.clone()
			.gt(parse_f64(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::Gte => expr
			.clone()
			.gte(parse_f64(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::Lt => expr
			.clone()
			.lt(parse_f64(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::Lte => expr
			.clone()
			.lte(parse_f64(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::Range => {
			let (lo, hi) = req_range(cond)?;
			expr.clone()
				.range(parse_f64(lo, &cond.field)?, parse_f64(hi, &cond.field)?)
				.into_filter_condition()
		}
		LookupOp::In => {
			let vals = req_values(cond)?
				.iter()
				.map(|v| parse_f64(v, &cond.field))
				.collect::<Result<Vec<_>>>()?;
			expr.clone().is_in(vals).into_filter_condition()
		}
		LookupOp::NotIn => {
			let vals = req_values(cond)?
				.iter()
				.map(|v| parse_f64(v, &cond.field))
				.collect::<Result<Vec<_>>>()?;
			expr.clone().not_in(vals).into_filter_condition()
		}
		other => {
			return Err(Error::Invalid(format!(
				"lookup '{other}' is not supported for value_type 'number'"
			)));
		}
	};
	Ok(wrap_negated(
		pred,
		expr.is_null().into_filter_condition(),
		negated,
	))
}

fn compile_integer_condition(cond: &FieldCondition, negated: bool) -> Result<FilterCondition> {
	let expr = json_key_path(&cond.field)?.as_i64();
	if cond.op == LookupOp::NotIn && cond.values.as_ref().is_some_and(Vec::is_empty) {
		return Ok(if negated {
			expr.is_null().into_filter_condition()
		} else {
			expr.is_not_null().into_filter_condition()
		});
	}
	let pred = match cond.op {
		LookupOp::Exact => expr
			.clone()
			.eq(parse_i64(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::Ne => expr
			.clone()
			.ne(parse_i64(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::Gt => expr
			.clone()
			.gt(parse_i64(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::Gte => expr
			.clone()
			.gte(parse_i64(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::Lt => expr
			.clone()
			.lt(parse_i64(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::Lte => expr
			.clone()
			.lte(parse_i64(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::Range => {
			let (lo, hi) = req_range(cond)?;
			expr.clone()
				.range(parse_i64(lo, &cond.field)?, parse_i64(hi, &cond.field)?)
				.into_filter_condition()
		}
		LookupOp::In => {
			let vals = req_values(cond)?
				.iter()
				.map(|v| parse_i64(v, &cond.field))
				.collect::<Result<Vec<_>>>()?;
			expr.clone().is_in(vals).into_filter_condition()
		}
		LookupOp::NotIn => {
			let vals = req_values(cond)?
				.iter()
				.map(|v| parse_i64(v, &cond.field))
				.collect::<Result<Vec<_>>>()?;
			expr.clone().not_in(vals).into_filter_condition()
		}
		other => {
			return Err(Error::Invalid(format!(
				"lookup '{other}' is not supported for value_type 'integer'"
			)));
		}
	};
	Ok(wrap_negated(
		pred,
		expr.is_null().into_filter_condition(),
		negated,
	))
}

fn compile_bool_condition(cond: &FieldCondition, negated: bool) -> Result<FilterCondition> {
	let expr = json_key_path(&cond.field)?.as_bool();
	if cond.op == LookupOp::NotIn && cond.values.as_ref().is_some_and(Vec::is_empty) {
		return Ok(if negated {
			expr.is_null().into_filter_condition()
		} else {
			expr.is_not_null().into_filter_condition()
		});
	}
	let pred = match cond.op {
		LookupOp::Exact => expr
			.clone()
			.eq(parse_bool(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::Ne => expr
			.clone()
			.ne(parse_bool(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::In => {
			let vals = req_values(cond)?
				.iter()
				.map(|v| parse_bool(v, &cond.field))
				.collect::<Result<Vec<_>>>()?;
			expr.clone().is_in(vals).into_filter_condition()
		}
		LookupOp::NotIn => {
			let vals = req_values(cond)?
				.iter()
				.map(|v| parse_bool(v, &cond.field))
				.collect::<Result<Vec<_>>>()?;
			expr.clone().not_in(vals).into_filter_condition()
		}
		other => {
			return Err(Error::Invalid(format!(
				"lookup '{other}' is not supported for value_type 'boolean'"
			)));
		}
	};
	Ok(wrap_negated(
		pred,
		expr.is_null().into_filter_condition(),
		negated,
	))
}

fn compile_datetime_condition(cond: &FieldCondition, negated: bool) -> Result<FilterCondition> {
	let expr = json_key_path(&cond.field)?.as_timestamp();
	if cond.op == LookupOp::NotIn && cond.values.as_ref().is_some_and(Vec::is_empty) {
		return Ok(if negated {
			expr.is_null().into_filter_condition()
		} else {
			expr.is_not_null().into_filter_condition()
		});
	}
	let pred = match cond.op {
		LookupOp::Exact => expr
			.clone()
			.eq(parse_datetime(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::Ne => expr
			.clone()
			.ne(parse_datetime(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::Gt => expr
			.clone()
			.gt(parse_datetime(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::Gte => expr
			.clone()
			.gte(parse_datetime(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::Lt => expr
			.clone()
			.lt(parse_datetime(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::Lte => expr
			.clone()
			.lte(parse_datetime(req_val(cond)?, &cond.field)?)
			.into_filter_condition(),
		LookupOp::Range => {
			let (lo, hi) = req_range(cond)?;
			expr.clone()
				.range(
					parse_datetime(lo, &cond.field)?,
					parse_datetime(hi, &cond.field)?,
				)
				.into_filter_condition()
		}
		LookupOp::In => {
			let vals = req_values(cond)?
				.iter()
				.map(|v| parse_datetime(v, &cond.field))
				.collect::<Result<Vec<_>>>()?;
			expr.clone().is_in(vals).into_filter_condition()
		}
		LookupOp::NotIn => {
			let vals = req_values(cond)?
				.iter()
				.map(|v| parse_datetime(v, &cond.field))
				.collect::<Result<Vec<_>>>()?;
			expr.clone().not_in(vals).into_filter_condition()
		}
		other => {
			return Err(Error::Invalid(format!(
				"lookup '{other}' is not supported for value_type 'datetime'"
			)));
		}
	};
	Ok(wrap_negated(
		pred,
		expr.is_null().into_filter_condition(),
		negated,
	))
}

fn req_val(cond: &FieldCondition) -> Result<&Value> {
	cond.value
		.as_ref()
		.ok_or_else(|| Error::Invalid(format!("lookup '{}' requires 'value'", cond.op)))
}

fn req_values(cond: &FieldCondition) -> Result<&[Value]> {
	cond.values
		.as_deref()
		.ok_or_else(|| Error::Invalid(format!("lookup '{}' requires 'values'", cond.op)))
}

fn req_range(cond: &FieldCondition) -> Result<(&Value, &Value)> {
	let Some((lo, hi)) = cond.range.as_ref() else {
		return Err(Error::Invalid(
			"lookup 'range' requires a two-element range".into(),
		));
	};
	Ok((lo, hi))
}

/// Builds a single typed `OrderedExpression` with explicit `NULLS LAST`.
pub(crate) fn compile_sort(spec: &SortSpec) -> Result<OrderedExpression<RecordRow>> {
	let path = json_key_path(&spec.field)?;
	let ordered = match (spec.value_type, spec.direction) {
		(FieldValueType::Text, SortDirection::Asc) => path.as_text().asc(),
		(FieldValueType::Text, SortDirection::Desc) => path.as_text().desc(),
		(FieldValueType::Number, SortDirection::Asc) => path.as_f64().asc(),
		(FieldValueType::Number, SortDirection::Desc) => path.as_f64().desc(),
		(FieldValueType::Integer, SortDirection::Asc) => path.as_i64().asc(),
		(FieldValueType::Integer, SortDirection::Desc) => path.as_i64().desc(),
		(FieldValueType::Boolean, SortDirection::Asc) => path.as_bool().asc(),
		(FieldValueType::Boolean, SortDirection::Desc) => path.as_bool().desc(),
		(FieldValueType::Datetime, SortDirection::Asc) => path.as_timestamp().asc(),
		(FieldValueType::Datetime, SortDirection::Desc) => path.as_timestamp().desc(),
	};
	Ok(ordered.nulls_last())
}

/// Executes a filtered, sorted, paginated record query.
///
/// Single-key sorting runs directly in PostgreSQL via `QuerySet::order_by`.
/// Reinhardt `4660a68` implements `IntoOrderBy` only for a single
/// `OrderedExpression`, so multi-key sorting filters in PostgreSQL via
/// `JsonKeyPath` and performs stable nulls-last multi-key sorting plus
/// pagination in Rust without dropping secondary keys.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_record_query(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
	filter: Option<&FilterExpr>,
	sort: &[SortSpec],
	limit: usize,
	offset: usize,
	include_deleted: bool,
) -> Result<(Vec<RecordRow>, usize)> {
	let mut qs = base_queryset(tenant, node, collection_id, include_deleted);
	if let Some(expr) = filter {
		qs = qs.filter(compile_filter(expr)?);
	}
	let total = qs.count_with_executor(tx).await.map_err(framework)?;
	if total == 0 || limit == 0 || offset >= total {
		return Ok((Vec::new(), total));
	}
	if sort.len() <= 1 {
		let ordered_qs = match sort.first() {
			Some(spec) => qs.order_by(compile_sort(spec)?),
			None => qs.order_by(&["created_at", "id"]),
		};
		let rows = ordered_qs
			.offset(offset)
			.limit(limit)
			.all_with_executor(tx)
			.await
			.map_err(framework)?;
		return Ok((rows, total));
	}
	let mut rows = qs.all_with_executor(tx).await.map_err(framework)?;
	rows.sort_by(|a, b| compare_record_rows(a, b, sort));
	let page = rows.into_iter().skip(offset).take(limit).collect();
	Ok((page, total))
}

fn compare_record_rows(a: &RecordRow, b: &RecordRow, sort: &[SortSpec]) -> Ordering {
	for spec in sort {
		let va = extract_path(&a.data.0, &spec.field);
		let vb = extract_path(&b.data.0, &spec.field);
		let ord = compare_typed_nulls_last(va, vb, spec.value_type, spec.direction);
		if ord != Ordering::Equal {
			return ord;
		}
	}
	a.created_at
		.cmp(&b.created_at)
		.then_with(|| a.id.cmp(&b.id))
}

fn compare_typed_nulls_last(
	a: Option<&Value>,
	b: Option<&Value>,
	value_type: FieldValueType,
	direction: SortDirection,
) -> Ordering {
	match (typed_ord_key(a, value_type), typed_ord_key(b, value_type)) {
		(Some(ka), Some(kb)) => {
			let base = ka.cmp_key(&kb);
			match direction {
				SortDirection::Asc => base,
				SortDirection::Desc => base.reverse(),
			}
		}
		(Some(_), None) => Ordering::Less,
		(None, Some(_)) => Ordering::Greater,
		(None, None) => Ordering::Equal,
	}
}

enum OrdKey<'a> {
	Text(&'a str),
	Number(f64),
	Integer(i64),
	Bool(bool),
	Datetime(DateTime<Utc>),
}

impl OrdKey<'_> {
	fn cmp_key(&self, other: &Self) -> Ordering {
		match (self, other) {
			(Self::Text(a), Self::Text(b)) => a.cmp(b),
			(Self::Number(a), Self::Number(b)) => a.total_cmp(b),
			(Self::Integer(a), Self::Integer(b)) => a.cmp(b),
			(Self::Bool(a), Self::Bool(b)) => a.cmp(b),
			(Self::Datetime(a), Self::Datetime(b)) => a.cmp(b),
			_ => Ordering::Equal,
		}
	}
}

fn typed_ord_key(value: Option<&Value>, value_type: FieldValueType) -> Option<OrdKey<'_>> {
	let val = value?;
	if val.is_null() {
		return None;
	}
	match value_type {
		FieldValueType::Text => val.as_str().map(OrdKey::Text),
		FieldValueType::Number => val.as_f64().filter(|n| n.is_finite()).map(OrdKey::Number),
		FieldValueType::Integer => val.as_i64().map(OrdKey::Integer),
		FieldValueType::Boolean => val.as_bool().map(OrdKey::Bool),
		FieldValueType::Datetime => val
			.as_str()
			.and_then(|s| DateTime::parse_from_rfc3339(s).ok())
			.map(|dt| OrdKey::Datetime(dt.with_timezone(&Utc))),
	}
}

/// One aggregated row returned by [`execute_aggregate_query`].
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AggregateRowResult {
	pub groups: Map<String, Value>,
	pub total_count: i64,
	pub values: Map<String, Value>,
	pub skipped: BTreeMap<String, i64>,
}

fn apply_group_expr(
	qs: QuerySet<RecordRow>,
	alias: &str,
	spec: &GroupBySpec,
) -> Result<QuerySet<RecordRow>> {
	let path = json_key_path(&spec.field)?;
	Ok(match spec.value_type {
		FieldValueType::Text => {
			let expr = path.as_text();
			qs.group_by_expr(expr.clone()).select_expr(alias, expr)
		}
		FieldValueType::Number => {
			let expr = path.as_f64();
			qs.group_by_expr(expr.clone()).select_expr(alias, expr)
		}
		FieldValueType::Integer => {
			let expr = path.as_i64();
			qs.group_by_expr(expr.clone()).select_expr(alias, expr)
		}
		FieldValueType::Boolean => {
			let expr = path.as_bool();
			qs.group_by_expr(expr.clone()).select_expr(alias, expr)
		}
		FieldValueType::Datetime => {
			let expr = path.as_timestamp();
			qs.group_by_expr(expr.clone()).select_expr(alias, expr)
		}
	})
}

fn count_expr_for_field(
	path: &FieldPath,
	value_type: FieldValueType,
) -> Result<TypedExpression<RecordRow, i64, AggregateKind>> {
	let key = json_key_path(path)?;
	Ok(match value_type {
		FieldValueType::Text => func::count(key.as_text()),
		FieldValueType::Number => func::count(key.as_f64()),
		FieldValueType::Integer => func::count(key.as_i64()),
		FieldValueType::Boolean => func::count(key.as_bool()),
		FieldValueType::Datetime => func::count(key.as_timestamp()),
	})
}

type AggregateLabelPair = (
	Option<LabeledExpression<RecordRow, AggregateKind>>,
	Option<LabeledExpression<RecordRow, AggregateKind>>,
);

fn build_aggregate_labels(spec: &AggregateSpec, index: usize) -> Result<AggregateLabelPair> {
	spec.validate()?;
	let val_alias = format!("agg_{index}");
	let cnt_alias = format!("agg_{index}_cnt");
	match spec.op {
		AggregateOp::Count => match (&spec.field, spec.value_type) {
			(None, None) => Ok((None, None)),
			(Some(field), Some(vt)) => {
				let cnt = count_expr_for_field(field, vt)?
					.label(&val_alias)
					.map_err(framework)?;
				Ok((Some(cnt), None))
			}
			_ => unreachable!("validated by AggregateSpec::validate"),
		},
		AggregateOp::Sum => {
			let field = spec
				.field
				.as_ref()
				.ok_or_else(|| Error::Invalid("sum aggregate requires a field".into()))?;
			let vt = spec
				.value_type
				.ok_or_else(|| Error::Invalid("sum aggregate requires value_type".into()))?;
			let key = json_key_path(field)?;
			let val_expr = match vt {
				FieldValueType::Number => func::sum(key.as_f64())
					.label(&val_alias)
					.map_err(framework)?,
				FieldValueType::Integer => func::sum(key.as_i64())
					.label(&val_alias)
					.map_err(framework)?,
				other => {
					return Err(Error::Invalid(format!(
						"sum aggregate requires value_type 'number' or 'integer', got '{other}'"
					)));
				}
			};
			let cnt_expr = count_expr_for_field(field, vt)?
				.label(&cnt_alias)
				.map_err(framework)?;
			Ok((Some(val_expr), Some(cnt_expr)))
		}
		AggregateOp::Avg => {
			let field = spec
				.field
				.as_ref()
				.ok_or_else(|| Error::Invalid("avg aggregate requires a field".into()))?;
			let vt = spec
				.value_type
				.ok_or_else(|| Error::Invalid("avg aggregate requires value_type".into()))?;
			let key = json_key_path(field)?;
			let val_expr = match vt {
				FieldValueType::Number => func::avg(key.as_f64())
					.label(&val_alias)
					.map_err(framework)?,
				FieldValueType::Integer => func::avg(key.as_i64())
					.label(&val_alias)
					.map_err(framework)?,
				other => {
					return Err(Error::Invalid(format!(
						"avg aggregate requires value_type 'number' or 'integer', got '{other}'"
					)));
				}
			};
			let cnt_expr = count_expr_for_field(field, vt)?
				.label(&cnt_alias)
				.map_err(framework)?;
			Ok((Some(val_expr), Some(cnt_expr)))
		}
		AggregateOp::Min => {
			let field = spec
				.field
				.as_ref()
				.ok_or_else(|| Error::Invalid("min aggregate requires a field".into()))?;
			let vt = spec
				.value_type
				.ok_or_else(|| Error::Invalid("min aggregate requires value_type".into()))?;
			let key = json_key_path(field)?;
			let val_expr = match vt {
				FieldValueType::Text => func::min(key.as_text())
					.label(&val_alias)
					.map_err(framework)?,
				FieldValueType::Number => func::min(key.as_f64())
					.label(&val_alias)
					.map_err(framework)?,
				FieldValueType::Integer => func::min(key.as_i64())
					.label(&val_alias)
					.map_err(framework)?,
				FieldValueType::Datetime => func::min(key.as_timestamp())
					.label(&val_alias)
					.map_err(framework)?,
				// Reinhardt OrderedAggregateStorage does not implement bool.
				FieldValueType::Boolean => {
					return Err(Error::Invalid(
						"min aggregate is not supported for value_type 'boolean'".into(),
					));
				}
			};
			let cnt_expr = count_expr_for_field(field, vt)?
				.label(&cnt_alias)
				.map_err(framework)?;
			Ok((Some(val_expr), Some(cnt_expr)))
		}
		AggregateOp::Max => {
			let field = spec
				.field
				.as_ref()
				.ok_or_else(|| Error::Invalid("max aggregate requires a field".into()))?;
			let vt = spec
				.value_type
				.ok_or_else(|| Error::Invalid("max aggregate requires value_type".into()))?;
			let key = json_key_path(field)?;
			let val_expr = match vt {
				FieldValueType::Text => func::max(key.as_text())
					.label(&val_alias)
					.map_err(framework)?,
				FieldValueType::Number => func::max(key.as_f64())
					.label(&val_alias)
					.map_err(framework)?,
				FieldValueType::Integer => func::max(key.as_i64())
					.label(&val_alias)
					.map_err(framework)?,
				FieldValueType::Datetime => func::max(key.as_timestamp())
					.label(&val_alias)
					.map_err(framework)?,
				// Reinhardt OrderedAggregateStorage does not implement bool.
				FieldValueType::Boolean => {
					return Err(Error::Invalid(
						"max aggregate is not supported for value_type 'boolean'".into(),
					));
				}
			};
			let cnt_expr = count_expr_for_field(field, vt)?
				.label(&cnt_alias)
				.map_err(framework)?;
			Ok((Some(val_expr), Some(cnt_expr)))
		}
	}
}

fn parse_numeric_string(s: &str) -> Value {
	if !s.contains('.')
		&& let Ok(i) = s.parse::<i64>()
	{
		return json!(i);
	}
	if let Ok(f) = s.parse::<f64>()
		&& f.is_finite()
	{
		return json!(f);
	}
	Value::String(s.to_owned())
}

fn aggregate_value_to_json(value: &AggregateValue) -> Value {
	match value {
		AggregateValue::Integer(v) => json!(v),
		AggregateValue::Float(v) => json!(v),
		AggregateValue::Decimal(v) => parse_numeric_string(&v.to_string()),
		AggregateValue::String(v) => json!(v),
		AggregateValue::Bool(v) => json!(v),
		AggregateValue::Bytes(v) => json!(v),
		AggregateValue::Json(v) => v.clone(),
		AggregateValue::Uuid(v) => json!(v.to_string()),
		AggregateValue::Date(v) => json!(v.to_string()),
		AggregateValue::Time(v) => json!(v.to_string()),
		AggregateValue::DateTime(AggregateDateTime::Utc(dt)) => json!(dt.to_rfc3339()),
		AggregateValue::DateTime(AggregateDateTime::Naive(dt)) => json!(dt.to_string()),
		AggregateValue::Null => Value::Null,
	}
}

fn row_skipped(total: i64, non_null_count: i64) -> i64 {
	total.saturating_sub(non_null_count).max(0)
}

/// Runs a typed aggregate query (with optional `group_by`) via Reinhardt `JsonKeyPath`.
///
/// For every typed aggregate, reports `skipped = count_all - count(typed_expr)`
/// so callers can distinguish missing, null, and type-mismatched values.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_aggregate_query(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	collection_id: Uuid,
	filter: Option<&FilterExpr>,
	group_by: &[GroupBySpec],
	aggregates: &[AggregateSpec],
	include_deleted: bool,
) -> Result<Vec<AggregateRowResult>> {
	let mut qs = base_queryset(tenant, node, collection_id, include_deleted);
	if let Some(expr) = filter {
		qs = qs.filter(compile_filter(expr)?);
	}
	let row_total_label = func::count_all::<RecordRow>()
		.label("row_total_cnt")
		.map_err(framework)?;

	if group_by.is_empty() {
		let mut exprs: Vec<LabeledExpression<RecordRow, AggregateKind>> = vec![row_total_label];
		let mut has_cnt: Vec<bool> = Vec::with_capacity(aggregates.len());
		for (i, spec) in aggregates.iter().enumerate() {
			let (val_expr, cnt_expr) = build_aggregate_labels(spec, i)?;
			let paired = cnt_expr.is_some();
			if let Some(expr) = val_expr {
				exprs.push(expr);
			}
			if let Some(expr) = cnt_expr {
				exprs.push(expr);
			}
			has_cnt.push(paired);
		}
		let result = qs
			.aggregate_with_executor(exprs, tx)
			.await
			.map_err(framework)?;
		let total_count = result.get_i64("row_total_cnt").unwrap_or(0);
		let mut values = Map::new();
		let mut skipped = BTreeMap::new();
		for (i, spec) in aggregates.iter().enumerate() {
			let val_alias = format!("agg_{i}");
			let cnt_alias = format!("agg_{i}_cnt");
			if spec.op == AggregateOp::Count && spec.field.is_none() {
				values.insert(spec.name.clone(), json!(total_count));
				skipped.insert(spec.name.clone(), 0);
				continue;
			}
			let val = result
				.get(&val_alias)
				.map(aggregate_value_to_json)
				.unwrap_or(Value::Null);
			let non_null = if has_cnt[i] {
				result.get_i64(&cnt_alias).unwrap_or(0)
			} else {
				result.get_i64(&val_alias).unwrap_or(0)
			};
			values.insert(spec.name.clone(), val);
			skipped.insert(spec.name.clone(), row_skipped(total_count, non_null));
		}
		return Ok(vec![AggregateRowResult {
			groups: Map::new(),
			total_count,
			values,
			skipped,
		}]);
	}

	for (j, group) in group_by.iter().enumerate() {
		qs = apply_group_expr(qs, &format!("grp_{j}"), group)?;
	}
	qs = qs.annotate(row_total_label).map_err(framework)?;
	let mut has_cnt: Vec<bool> = Vec::with_capacity(aggregates.len());
	for (i, spec) in aggregates.iter().enumerate() {
		let (val_expr, cnt_expr) = build_aggregate_labels(spec, i)?;
		let paired = cnt_expr.is_some();
		if let Some(expr) = val_expr {
			qs = qs.annotate(expr).map_err(framework)?;
		}
		if let Some(expr) = cnt_expr {
			qs = qs.annotate(expr).map_err(framework)?;
		}
		has_cnt.push(paired);
	}
	let rows: Vec<QueryRow> = qs.rows_with_executor(tx).await.map_err(framework)?;
	let mut out = Vec::with_capacity(rows.len());
	for row in rows {
		let mut groups = Map::new();
		for (j, group) in group_by.iter().enumerate() {
			let key = format!("grp_{j}");
			let value = row.data.get(&key).cloned().unwrap_or(Value::Null);
			groups.insert(group.field.as_str().to_owned(), value);
		}
		let total_count = row.get::<i64>("row_total_cnt").unwrap_or(0);
		let mut values = Map::new();
		let mut skipped = BTreeMap::new();
		for (i, spec) in aggregates.iter().enumerate() {
			let val_alias = format!("agg_{i}");
			let cnt_alias = format!("agg_{i}_cnt");
			if spec.op == AggregateOp::Count && spec.field.is_none() {
				values.insert(spec.name.clone(), json!(total_count));
				skipped.insert(spec.name.clone(), 0);
				continue;
			}
			let raw_val = row.data.get(&val_alias).cloned().unwrap_or(Value::Null);
			let val = match (spec.value_type, raw_val) {
				(Some(FieldValueType::Integer | FieldValueType::Number), Value::String(s)) => {
					parse_numeric_string(&s)
				}
				(_, other) => other,
			};
			let non_null = if has_cnt[i] {
				row.get::<i64>(&cnt_alias).unwrap_or(0)
			} else {
				row.get::<i64>(&val_alias).unwrap_or(0)
			};
			values.insert(spec.name.clone(), val);
			skipped.insert(spec.name.clone(), row_skipped(total_count, non_null));
		}
		out.push(AggregateRowResult {
			groups,
			total_count,
			values,
			skipped,
		});
	}
	Ok(out)
}
