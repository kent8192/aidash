//! Check the exact policy templates in both the schema and coverage tests.
use aidash_server::database::policy::{disable, enable};

pub fn assert_template(label: &str, tables: &[&str], sql: &str, reverse_sql: Option<&str>) {
	let (forward, backward) = if label == "identity.0179_cell_node_copies" {
		// The published asset also creates the gateway predicate. Keep both
		// policies exact and check the function and its inverse independently.
		assert_eq!(tables, ["cell_home_revisions", "cell_node_copies"]);
		let home = &tables[..1];
		let copies = &tables[1..];
		let function = r#"-- A gateway receives a boolean, never Directory access or a grant on receipts.
CREATE FUNCTION public.aidash_node_writable(t text, n text) RETURNS boolean
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT (t = public.aidash_scope_tenant() OR public.aidash_deployment_scope()) AND NOT EXISTS (
        SELECT 1 FROM public.cell_node_copies
        WHERE tenant = t AND node = n AND (phase <> 'active' OR home_seen_at IS NULL
            OR home_seen_at <= clock_timestamp() - interval '5 seconds')
    )
$$;
"#;
		(
			format!("{}\n{}\n{function}", enable(home), enable(copies)),
			format!(
				"{}\n\nDROP FUNCTION public.aidash_node_writable(text,text);\n{}",
				disable(home),
				disable(copies)
			),
		)
	} else {
		(enable(tables), disable(tables))
	};
	assert_eq!(sql, forward, "{label}");
	assert_eq!(reverse_sql, Some(backward.as_str()), "{label} reversed");
}
