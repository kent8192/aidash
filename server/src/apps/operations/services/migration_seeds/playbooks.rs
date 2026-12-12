//! Static Query output for the two atomic saved Topology migrations.
//! The Registry's ordered JSONB aggregation lives in a temporary function
//! created and dropped by the surrounding DDL in each direction.
use reinhardt::query::{
	Alias, Expr, ExprTrait, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SimpleExpr,
};

fn function(name: &str, args: Vec<SimpleExpr>) -> SimpleExpr {
	SimpleExpr::FunctionCall(Alias::new(name).into_iden(), args)
}

pub(super) fn registry(from: &str, to: &str) -> String {
	let update = Query::update()
		.table(Alias::new("registry"))
		.value(Alias::new("kind"), to)
		.value_expr(
			Alias::new("metadata"),
			function(
				"pg_temp.aidash_convert_team",
				vec![Expr::col("metadata").into()],
			),
		)
		.and_where(Expr::col("kind").eq(from))
		.to_string(PostgresQueryBuilder);
	format!("{update};\n")
}

fn field(name: &str) -> SimpleExpr {
	function(
		"jsonb_extract_path",
		vec![Expr::col("playbooks").into(), Expr::value(name).into()],
	)
}

fn is_object() -> SimpleExpr {
	function("jsonb_typeof", vec![Expr::col("playbooks").into()]).eq("object")
}

pub(super) fn threads_forward() -> String {
	let column = Expr::col("playbooks");
	let items = function("jsonb_build_array", vec![column.clone().into()]);
	let choice = function(
		"jsonb_build_object",
		vec![
			Expr::value("use").into(),
			Expr::value("as_written").into(),
			Expr::value("items").into(),
			items,
		],
	);
	let converted = Expr::case()
		.when(
			is_object()
				.and(field("id").is_not_null())
				.and(field("version").is_not_null()),
			choice,
		)
		.when(
			column.clone().eq(function(
				"to_jsonb",
				vec![
					Expr::value("tenant_configurator")
						.cast_as(Alias::new("text"))
						.into(),
				],
			)),
			column,
		)
		.else_result(Expr::null());
	let update = Query::update()
		.table(Alias::new("threads"))
		.value_expr(Alias::new("playbooks"), converted)
		.to_string(PostgresQueryBuilder);
	format!("{update};\n")
}

pub(super) fn threads_backward() -> String {
	let update = Query::update()
		.table(Alias::new("threads"))
		.value_expr(
			Alias::new("playbooks"),
			function(
				"jsonb_extract_path",
				vec![field("items"), Expr::value("0").into()],
			),
		)
		.and_where(is_object())
		.to_string(PostgresQueryBuilder);
	format!("{update};\n")
}
