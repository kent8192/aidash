use super::*;
use rstest::rstest;
use serde_json::{Value, json};

#[rstest]
fn a_locked_model_reads_its_byte_columns() {
	#[derive(serde::Deserialize)]
	struct Stored {
		id: i32,
		token_hash: Vec<u8>,
		next_hash: Option<Vec<u8>>,
	}
	let mut row = reinhardt::db::backends::Row::new();
	row.insert("id".into(), QueryValue::Int32(7));
	row.insert("token_hash".into(), QueryValue::Bytes(vec![0, 127, 255]));
	row.insert("next_hash".into(), QueryValue::Null);

	let stored: Stored = Row(row).into_model().unwrap();

	assert_eq!(stored.id, 7);
	assert_eq!(stored.token_hash, [0, 127, 255]);
	assert_eq!(stored.next_hash, None);
}

#[rstest]
#[case::sql_null(QueryValue::Null, None)]
#[case::json_sql_null(QueryValue::Json(None), None)]
#[case::json_null(QueryValue::Json(Some(Box::new(Value::Null))), Some(Value::Null))]
#[case::json_string(QueryValue::Json(Some(Box::new(json!("null")))), Some(json!("null")))]
fn nullable_json_retains_database_null_identity(
	#[case] value: QueryValue,
	#[case] expected: Option<Value>,
) {
	// Arrange
	let mut row = reinhardt::db::backends::Row::new();
	row.insert("payload".into(), value);
	// Act
	let actual = Row(row).try_get::<Option<Value>>("payload").unwrap();
	// Assert
	assert_eq!(actual, expected);
}

#[rstest]
fn tuple_projections_follow_explicit_columns_not_hash_map_order() {
	// Arrange
	let mut row = reinhardt::db::backends::Row::new();
	row.insert("z_name".into(), QueryValue::String("agent".into()));
	row.insert("a_revision".into(), QueryValue::Int(19));
	// Act
	let actual = <(String, i64)>::decode(&Row(row), &["z_name", "a_revision"]).unwrap();
	// Assert
	assert_eq!(actual, ("agent".into(), 19));
}

mod outside_tx;
pub(crate) use outside_tx::DelayProxy;
