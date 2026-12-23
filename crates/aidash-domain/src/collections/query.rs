//! Typed query AST, validation, and pure evaluator matching PostgreSQL
//! `JsonKeyPath` semantics (#1655 decision 23).
use super::{
	rules::{extract_path, is_empty_value, value_matches_type},
	types::{FieldPath, FieldValueType},
};
use crate::{Error, Result};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{cmp::Ordering, fmt, str::FromStr};

const MAX_FILTER_DEPTH: usize = 32;

/// All 20 Reinhardt query lookup operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub enum LookupOp {
	#[serde(rename = "exact")]
	Exact,
	#[serde(rename = "iexact")]
	IExact,
	#[serde(rename = "ne")]
	Ne,
	#[serde(rename = "contains")]
	Contains,
	#[serde(rename = "icontains")]
	IContains,
	#[serde(rename = "startswith")]
	StartsWith,
	#[serde(rename = "istartswith")]
	IStartsWith,
	#[serde(rename = "endswith")]
	EndsWith,
	#[serde(rename = "iendswith")]
	IEndsWith,
	#[serde(rename = "regex")]
	Regex,
	#[serde(rename = "iregex")]
	IRegex,
	#[serde(rename = "gt")]
	Gt,
	#[serde(rename = "gte")]
	Gte,
	#[serde(rename = "lt")]
	Lt,
	#[serde(rename = "lte")]
	Lte,
	#[serde(rename = "range")]
	Range,
	#[serde(rename = "in")]
	In,
	#[serde(rename = "not_in")]
	NotIn,
	#[serde(rename = "isnull")]
	IsNull,
	#[serde(rename = "isnotnull")]
	IsNotNull,
}

impl LookupOp {
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Exact => "exact",
			Self::IExact => "iexact",
			Self::Ne => "ne",
			Self::Contains => "contains",
			Self::IContains => "icontains",
			Self::StartsWith => "startswith",
			Self::IStartsWith => "istartswith",
			Self::EndsWith => "endswith",
			Self::IEndsWith => "iendswith",
			Self::Regex => "regex",
			Self::IRegex => "iregex",
			Self::Gt => "gt",
			Self::Gte => "gte",
			Self::Lt => "lt",
			Self::Lte => "lte",
			Self::Range => "range",
			Self::In => "in",
			Self::NotIn => "not_in",
			Self::IsNull => "isnull",
			Self::IsNotNull => "isnotnull",
		}
	}

	pub fn parse(value: &str) -> Result<Self> {
		Ok(match value {
			"exact" => Self::Exact,
			"iexact" => Self::IExact,
			"ne" => Self::Ne,
			"contains" => Self::Contains,
			"icontains" => Self::IContains,
			"startswith" => Self::StartsWith,
			"istartswith" => Self::IStartsWith,
			"endswith" => Self::EndsWith,
			"iendswith" => Self::IEndsWith,
			"regex" => Self::Regex,
			"iregex" => Self::IRegex,
			"gt" => Self::Gt,
			"gte" => Self::Gte,
			"lt" => Self::Lt,
			"lte" => Self::Lte,
			"range" => Self::Range,
			"in" => Self::In,
			"not_in" => Self::NotIn,
			"isnull" => Self::IsNull,
			"isnotnull" => Self::IsNotNull,
			other => return Err(Error::Invalid(format!("unknown lookup operator {other}"))),
		})
	}

	pub const fn is_null_check(self) -> bool {
		matches!(self, Self::IsNull | Self::IsNotNull)
	}

	pub const fn is_string_only(self) -> bool {
		matches!(
			self,
			Self::IExact
				| Self::Contains
				| Self::IContains
				| Self::StartsWith
				| Self::IStartsWith
				| Self::EndsWith
				| Self::IEndsWith
				| Self::Regex
				| Self::IRegex
		)
	}

	pub const fn is_ordered(self) -> bool {
		matches!(
			self,
			Self::Gt | Self::Gte | Self::Lt | Self::Lte | Self::Range
		)
	}
}

impl fmt::Display for LookupOp {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(self.as_str())
	}
}

impl FromStr for LookupOp {
	type Err = Error;

	fn from_str(value: &str) -> Result<Self> {
		Self::parse(value)
	}
}

/// Boolean filter tree over typed JSON field conditions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FilterExpr {
	And(Vec<FilterExpr>),
	Or(Vec<FilterExpr>),
	Not(Box<FilterExpr>),
	Condition(FieldCondition),
}

impl FilterExpr {
	pub fn validate(&self) -> Result<()> {
		self.validate_depth(0)
	}

	fn validate_depth(&self, depth: usize) -> Result<()> {
		if depth > MAX_FILTER_DEPTH {
			return Err(Error::Invalid(format!(
				"filter nesting depth must be at most {MAX_FILTER_DEPTH}"
			)));
		}
		match self {
			Self::And(exprs) | Self::Or(exprs) => {
				for expr in exprs {
					expr.validate_depth(depth + 1)?;
				}
			}
			Self::Not(expr) => expr.validate_depth(depth + 1)?,
			Self::Condition(cond) => cond.validate()?,
		}
		Ok(())
	}
}

/// Leaf condition comparing a JSON field path with an explicitly typed operand.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FieldCondition {
	pub field: FieldPath,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub value_type: Option<FieldValueType>,
	pub op: LookupOp,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub value: Option<Value>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub values: Option<Vec<Value>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub range: Option<(Value, Value)>,
}

impl FieldCondition {
	/// Checks operator requirements, declared `value_type` compatibility, operand
	/// shape, and regex syntax.
	pub fn validate(&self) -> Result<()> {
		if self.op.is_null_check() {
			if self.value.is_some() || self.values.is_some() || self.range.is_some() {
				return Err(Error::Invalid(format!(
					"lookup '{}' does not accept value, values, or range",
					self.op
				)));
			}
			return Ok(());
		}

		let Some(value_type) = self.value_type else {
			return Err(Error::Invalid(format!(
				"lookup '{}' requires an explicit value_type",
				self.op
			)));
		};

		if self.op.is_string_only() && value_type != FieldValueType::Text {
			return Err(Error::Invalid(format!(
				"lookup '{}' requires value_type 'text', got '{value_type}'",
				self.op
			)));
		}

		if self.op.is_ordered() && value_type == FieldValueType::Boolean {
			return Err(Error::Invalid(format!(
				"lookup '{}' does not support value_type 'boolean'",
				self.op
			)));
		}

		match self.op {
			LookupOp::Range => {
				if self.value.is_some() || self.values.is_some() {
					return Err(Error::Invalid("lookup 'range' accepts only 'range'".into()));
				}
				let Some((lo, hi)) = &self.range else {
					return Err(Error::Invalid(
						"lookup 'range' requires a two-element range".into(),
					));
				};
				if !value_matches_type(lo, value_type) || !value_matches_type(hi, value_type) {
					return Err(Error::Invalid(format!(
						"range bounds for field '{}' must have type '{value_type}'",
						self.field
					)));
				}
			}
			LookupOp::In | LookupOp::NotIn => {
				if self.value.is_some() || self.range.is_some() {
					return Err(Error::Invalid(format!(
						"lookup '{}' accepts only 'values'",
						self.op
					)));
				}
				let Some(values) = &self.values else {
					return Err(Error::Invalid(format!(
						"lookup '{}' requires 'values'",
						self.op
					)));
				};
				if values.iter().any(|v| !value_matches_type(v, value_type)) {
					return Err(Error::Invalid(format!(
						"all entries in 'values' for field '{}' must have type '{value_type}'",
						self.field
					)));
				}
			}
			LookupOp::IsNull | LookupOp::IsNotNull => unreachable!(),
			_ => {
				if self.values.is_some() || self.range.is_some() {
					return Err(Error::Invalid(format!(
						"lookup '{}' accepts only 'value'",
						self.op
					)));
				}
				let Some(value) = &self.value else {
					return Err(Error::Invalid(format!(
						"lookup '{}' requires 'value'",
						self.op
					)));
				};
				if !value_matches_type(value, value_type) {
					return Err(Error::Invalid(format!(
						"value for field '{}' must have type '{value_type}'",
						self.field
					)));
				}
				if matches!(self.op, LookupOp::Regex | LookupOp::IRegex) {
					let pattern = value.as_str().ok_or_else(|| {
						Error::Invalid(format!("lookup '{}' requires a string pattern", self.op))
					})?;
					regex::RegexBuilder::new(pattern)
						.case_insensitive(self.op == LookupOp::IRegex)
						.build()
						.map_err(|e| Error::Invalid(format!("invalid regex pattern: {e}")))?;
				}
			}
		}

		Ok(())
	}
}

/// Sort direction for query results.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SortDirection {
	Asc,
	Desc,
}

impl SortDirection {
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Asc => "asc",
			Self::Desc => "desc",
		}
	}
}

impl fmt::Display for SortDirection {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(self.as_str())
	}
}

/// Typed sort specification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SortSpec {
	pub field: FieldPath,
	pub value_type: FieldValueType,
	pub direction: SortDirection,
}

/// Typed `group_by` specification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GroupBySpec {
	pub field: FieldPath,
	pub value_type: FieldValueType,
}

/// Supported aggregation functions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AggregateOp {
	Count,
	Sum,
	Avg,
	Min,
	Max,
}

impl AggregateOp {
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Count => "count",
			Self::Sum => "sum",
			Self::Avg => "avg",
			Self::Min => "min",
			Self::Max => "max",
		}
	}
}

impl fmt::Display for AggregateOp {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(self.as_str())
	}
}

/// Typed aggregation specification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AggregateSpec {
	pub name: String,
	pub op: AggregateOp,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub field: Option<FieldPath>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub value_type: Option<FieldValueType>,
}

impl AggregateSpec {
	/// Checks aggregate alias and field/`value_type` requirements:
	/// - `count` may omit both `field` and `value_type` (row count) or supply both.
	/// - `sum`/`avg` require `field` and `value_type` of `number` or `integer`.
	/// - `min`/`max` require both `field` and `value_type`.
	pub fn validate(&self) -> Result<()> {
		if self.name.trim().is_empty() || self.name.chars().any(char::is_control) {
			return Err(Error::Invalid(
				"aggregate name must be non-empty and contain no control characters".into(),
			));
		}
		match self.op {
			AggregateOp::Count => match (&self.field, self.value_type) {
				(None, None) | (Some(_), Some(_)) => Ok(()),
				_ => Err(Error::Invalid(
					"count aggregate must either omit both field and value_type or specify both"
						.into(),
				)),
			},
			AggregateOp::Sum | AggregateOp::Avg => {
				if self.field.is_none() {
					return Err(Error::Invalid(format!(
						"{} aggregate requires a field",
						self.op
					)));
				}
				if !matches!(
					self.value_type,
					Some(FieldValueType::Number | FieldValueType::Integer)
				) {
					return Err(Error::Invalid(format!(
						"{} aggregate requires value_type 'number' or 'integer'",
						self.op
					)));
				}
				Ok(())
			}
			AggregateOp::Min | AggregateOp::Max => {
				if self.field.is_none() || self.value_type.is_none() {
					return Err(Error::Invalid(format!(
						"{} aggregate requires both field and value_type",
						self.op
					)));
				}
				Ok(())
			}
		}
	}
}

/// Evaluates `filter` against `data` using PostgreSQL `JsonKeyPath` semantics:
/// missing fields, JSON `null`, and type mismatches do not match typed
/// comparisons; `isnull` matches missing or JSON `null`; `isnotnull` matches
/// present non-null values; `datetime` compares instants across offsets.
pub fn matches_filter(data: &Value, filter: &FilterExpr) -> bool {
	match filter {
		FilterExpr::And(exprs) => exprs.iter().all(|expr| matches_filter(data, expr)),
		FilterExpr::Or(exprs) => exprs.iter().any(|expr| matches_filter(data, expr)),
		FilterExpr::Not(expr) => !matches_filter(data, expr),
		FilterExpr::Condition(cond) => matches_condition(data, cond),
	}
}

fn matches_condition(data: &Value, cond: &FieldCondition) -> bool {
	let raw = extract_path(data, &cond.field);
	match cond.op {
		LookupOp::IsNull => return is_empty_value(raw),
		LookupOp::IsNotNull => return !is_empty_value(raw),
		_ => {}
	}
	let Some(value_type) = cond.value_type else {
		return false;
	};
	let Some(actual) = raw else {
		return false;
	};
	if actual.is_null() || !value_matches_type(actual, value_type) {
		return false;
	}
	match cond.op {
		LookupOp::Exact => cond
			.value
			.as_ref()
			.is_some_and(|target| equals_typed(actual, target, value_type) == Some(true)),
		LookupOp::Ne => cond
			.value
			.as_ref()
			.is_some_and(|target| equals_typed(actual, target, value_type) == Some(false)),
		LookupOp::In => cond.values.as_ref().is_some_and(|values| {
			values
				.iter()
				.any(|target| equals_typed(actual, target, value_type) == Some(true))
		}),
		LookupOp::NotIn => cond.values.as_ref().is_some_and(|values| {
			values
				.iter()
				.all(|target| equals_typed(actual, target, value_type) == Some(false))
		}),
		LookupOp::Gt => cond.value.as_ref().is_some_and(|target| {
			matches!(
				compare_typed(actual, target, value_type),
				Some(Ordering::Greater)
			)
		}),
		LookupOp::Gte => cond.value.as_ref().is_some_and(|target| {
			matches!(
				compare_typed(actual, target, value_type),
				Some(Ordering::Greater | Ordering::Equal)
			)
		}),
		LookupOp::Lt => cond.value.as_ref().is_some_and(|target| {
			matches!(
				compare_typed(actual, target, value_type),
				Some(Ordering::Less)
			)
		}),
		LookupOp::Lte => cond.value.as_ref().is_some_and(|target| {
			matches!(
				compare_typed(actual, target, value_type),
				Some(Ordering::Less | Ordering::Equal)
			)
		}),
		LookupOp::Range => cond.range.as_ref().is_some_and(|(lo, hi)| {
			matches!(
				(
					compare_typed(actual, lo, value_type),
					compare_typed(actual, hi, value_type),
				),
				(
					Some(Ordering::Greater | Ordering::Equal),
					Some(Ordering::Less | Ordering::Equal),
				)
			)
		}),
		LookupOp::IExact
		| LookupOp::Contains
		| LookupOp::IContains
		| LookupOp::StartsWith
		| LookupOp::IStartsWith
		| LookupOp::EndsWith
		| LookupOp::IEndsWith
		| LookupOp::Regex
		| LookupOp::IRegex => {
			if value_type != FieldValueType::Text {
				return false;
			}
			let (Some(a), Some(t)) = (actual.as_str(), cond.value.as_ref().and_then(Value::as_str))
			else {
				return false;
			};
			match cond.op {
				LookupOp::IExact => a.to_lowercase() == t.to_lowercase(),
				LookupOp::Contains => a.contains(t),
				LookupOp::IContains => a.to_lowercase().contains(&t.to_lowercase()),
				LookupOp::StartsWith => a.starts_with(t),
				LookupOp::IStartsWith => a.to_lowercase().starts_with(&t.to_lowercase()),
				LookupOp::EndsWith => a.ends_with(t),
				LookupOp::IEndsWith => a.to_lowercase().ends_with(&t.to_lowercase()),
				LookupOp::Regex => regex::RegexBuilder::new(t)
					.build()
					.is_ok_and(|re| re.is_match(a)),
				LookupOp::IRegex => regex::RegexBuilder::new(t)
					.case_insensitive(true)
					.build()
					.is_ok_and(|re| re.is_match(a)),
				_ => unreachable!(),
			}
		}
		LookupOp::IsNull | LookupOp::IsNotNull => unreachable!(),
	}
}

fn equals_typed(a: &Value, b: &Value, value_type: FieldValueType) -> Option<bool> {
	if !value_matches_type(a, value_type) || !value_matches_type(b, value_type) {
		return None;
	}
	Some(match value_type {
		FieldValueType::Text => a.as_str()? == b.as_str()?,
		FieldValueType::Number => a.as_f64()? == b.as_f64()?,
		FieldValueType::Integer => a.as_i64()? == b.as_i64()?,
		FieldValueType::Boolean => a.as_bool()? == b.as_bool()?,
		FieldValueType::Datetime => {
			let da = DateTime::parse_from_rfc3339(a.as_str()?)
				.ok()?
				.with_timezone(&Utc);
			let db = DateTime::parse_from_rfc3339(b.as_str()?)
				.ok()?
				.with_timezone(&Utc);
			da == db
		}
	})
}

fn compare_typed(a: &Value, b: &Value, value_type: FieldValueType) -> Option<Ordering> {
	if !value_matches_type(a, value_type) || !value_matches_type(b, value_type) {
		return None;
	}
	match value_type {
		FieldValueType::Text => Some(a.as_str()?.cmp(b.as_str()?)),
		FieldValueType::Number => a.as_f64()?.partial_cmp(&b.as_f64()?),
		FieldValueType::Integer => Some(a.as_i64()?.cmp(&b.as_i64()?)),
		FieldValueType::Boolean => None,
		FieldValueType::Datetime => {
			let da = DateTime::parse_from_rfc3339(a.as_str()?)
				.ok()?
				.with_timezone(&Utc);
			let db = DateTime::parse_from_rfc3339(b.as_str()?)
				.ok()?
				.with_timezone(&Utc);
			Some(da.cmp(&db))
		}
	}
}
