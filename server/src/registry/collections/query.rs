use super::*;
use domain::{AggregateOp, AggregateSpec, SortDirection};
use std::cmp::Ordering;

fn field(data: &Value, path: &FieldPath, ty: FieldValueType) -> Value {
	let Some(v) = extract_path(data, path) else {
		return Value::Null;
	};
	match ty {
		FieldValueType::Text if v.is_string() => v.clone(),
		FieldValueType::Boolean if v.is_boolean() => v.clone(),
		FieldValueType::Integer if v.is_i64() => v.clone(),
		FieldValueType::Number => json!(v.as_f64()),
		FieldValueType::Datetime => json!(
			v.as_str()
				.and_then(|s| DateTime::parse_from_rfc3339(s).ok())
				.map(|t| t
					.with_timezone(&Utc)
					.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true))
		),
		_ => Value::Null,
	}
}

fn cmp(a: &Value, b: &Value) -> Ordering {
	match (a, b) {
		(Value::Number(left), Value::Number(right)) => match (left.as_i64(), right.as_i64()) {
			(Some(i), Some(j)) => i.cmp(&j),
			_ => left
				.as_f64()
				.partial_cmp(&right.as_f64())
				.unwrap_or(Ordering::Equal),
		},
		(Value::String(l), Value::String(r)) => l.cmp(r),
		(Value::Bool(l), Value::Bool(r)) => l.cmp(r),
		_ => a.is_null().cmp(&b.is_null()),
	}
}

fn aggregate(rows: &[&Row], spec: &AggregateSpec) -> Result<Value> {
	spec.validate()?;
	let (Some(path), Some(ty)) = (&spec.field, spec.value_type) else {
		return Ok(json!(rows.len()));
	};
	let values: Vec<Value> = rows
		.iter()
		.map(|row| field(&row.data, path, ty))
		.filter(|v| !v.is_null())
		.collect();
	Ok(match spec.op {
		AggregateOp::Count => json!(values.len()),
		_ if values.is_empty() => Value::Null,
		AggregateOp::Min => values.into_iter().min_by(cmp).unwrap_or_default(),
		AggregateOp::Max => values.into_iter().max_by(cmp).unwrap_or_default(),
		AggregateOp::Sum | AggregateOp::Avg => {
			let sum = values.iter().filter_map(Value::as_f64).sum::<f64>();
			json!(if spec.op == AggregateOp::Avg {
				sum / values.len() as f64
			} else {
				sum
			})
		}
	})
}

fn group(records: &[Row], request: &RecordQueryInput) -> Result<Vec<Value>> {
	let grouping = request.group_by.as_deref().unwrap_or_default();
	let mut groups: BTreeMap<String, Vec<&Row>> = BTreeMap::new();
	if grouping.is_empty() {
		groups.insert("{}".into(), vec![]);
	}
	for row in records {
		let mut key = json!({});
		for item in grouping {
			key[item.field.as_str()] = field(&row.data, &item.field, item.value_type);
		}
		groups.entry(key.to_string()).or_default().push(row);
	}
	groups
		.into_iter()
		.map(|(key, rows)| {
			let mut result: Value = serde_json::from_str(&key)?;
			for spec in request.aggregates.as_deref().unwrap_or_default() {
				if result.get(&spec.name).is_some() {
					return Err(invalid("duplicate grouping or aggregate name"));
				}
				result[&spec.name] = aggregate(&rows, spec)?;
			}
			Ok(result)
		})
		.collect()
}

/// It takes no lock, so it has to run in one snapshot, as [`Store::look`] gives.
pub(super) async fn records(tx: &mut Tx, ws: WorkspaceId, req: &RecordQueryInput) -> Result<Value> {
	let id = find_live(tx, ws, &req.collection).await?.id;
	let offset = req.offset.unwrap_or_default();
	let limit = req.limit.unwrap_or(domain::DEFAULT_PAGE_LIMIT);
	if let Some(record) = req.versions_of {
		let history = Version::objects()
			.filter(Version::field_workspace_id().eq(ws.get()))
			.filter(Version::field_collection_id().eq(id))
			.filter(Version::field_record_id().eq(record))
			.order_by(&["version"])
			.offset(offset)
			.limit(limit)
			.all_with_executor(tx)
			.await?;
		return Ok(json!(history));
	}
	if let Some(filter) = &req.filter {
		filter.validate()?;
	}
	let aggregate = req.group_by.is_some() || req.aggregates.is_some();
	let page_in_db = !aggregate && req.sort.is_none() && req.filter.is_none();
	let mut query = Row::objects()
		.filter(Row::field_workspace_id().eq(ws.get()))
		.filter(Row::field_collection_id().eq(id));
	if let Some(record) = req.record_id {
		query = query.filter(Row::field_id().eq(record));
	}
	if !req.include_deleted.unwrap_or(false) {
		query = query.filter(Row::field_deleted_at().is_null());
	}
	if page_in_db {
		query = query
			.order_by(&["created_at", "id"])
			.offset(offset)
			.limit(limit);
	}
	let mut records = query.all_with_executor(tx).await?;
	if let Some(filter) = &req.filter {
		records.retain(|r| domain::matches_filter(&r.data, filter));
	}
	if !page_in_db {
		records.sort_by(|a, b| {
			for spec in req.sort.as_deref().unwrap_or_default() {
				let value = |row: &Row| field(&row.data, &spec.field, spec.value_type);
				let ordering = cmp(&value(a), &value(b));
				if ordering != Ordering::Equal {
					return if spec.direction == SortDirection::Desc {
						ordering.reverse()
					} else {
						ordering
					};
				}
			}
			(a.created_at, a.id).cmp(&(b.created_at, b.id))
		});
	}
	if aggregate {
		return Ok(Value::Array(
			group(&records, req)?
				.into_iter()
				.skip(offset)
				.take(limit)
				.collect(),
		));
	}
	if !page_in_db {
		records = records.into_iter().skip(offset).take(limit).collect();
	}
	let history = snapshots(tx, ws, id, &records).await?;
	let mut refs = vec![];
	if let Some(paths) = &req.include_references {
		let rules = rules(tx, ws, id).await?;
		for path in paths {
			let rule = rules
				.iter()
				.find(|rule| {
					rule.field_path.as_str() == path && matches!(rule.kind, Kind::Reference { .. })
				})
				.ok_or_else(|| invalid("expected a reference rule"))?;
			if let Kind::Reference {
				target_collection_id,
				..
			} = rule.kind
			{
				let ids = records
					.iter()
					.filter_map(|r| {
						extract_path(&r.data, &rule.field_path)?
							.as_str()?
							.parse::<Uuid>()
							.ok()
					})
					.collect::<BTreeSet<_>>();
				if ids.is_empty() {
					continue;
				}
				let targets = Row::objects()
					.filter(Row::field_workspace_id().eq(ws.get()))
					.filter(Row::field_collection_id().eq(target_collection_id))
					.filter(Row::field_id().is_in(ids))
					.filter(Row::field_deleted_at().is_null())
					.all_with_executor(tx)
					.await?;
				let versions = snapshots(tx, ws, target_collection_id, &targets).await?;
				let values = targets
					.iter()
					.map(|r| Ok((r.id, record(&versions, r)?)))
					.collect::<Result<BTreeMap<_, _>>>()?;
				refs.push((path.as_str(), rule.field_path.clone(), values));
			}
		}
	}
	let mut result = vec![];
	for row in records {
		let mut value = json!(record(&history, &row)?);
		for (path, field, targets) in &refs {
			let id = extract_path(&row.data, field)
				.and_then(Value::as_str)
				.and_then(|s| Uuid::parse_str(s).ok());
			if let Some(id) = id {
				let target = targets.get(&id);
				value["references"][*path] = json!({"deleted":target.is_none(),"record":target});
			}
		}
		result.push(value);
	}
	Ok(Value::Array(result))
}
