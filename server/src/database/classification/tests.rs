use super::*;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

#[path = "comparison.rs"]
mod comparison;
use comparison::{Observed, compare};

fn enforced() -> Observed {
	let template = crate::database::policy::EXPRESSION.to_owned();
	Observed {
		tenant_column: true,
		row_security: true,
		forced: true,
		policies: 1,
		policy: Some((
			crate::database::policy::POLICY.to_owned(),
			"ALL".to_owned(),
			vec!["public".to_owned()],
			template.clone(),
			template,
		)),
	}
}

fn open() -> Observed {
	Observed {
		tenant_column: false,
		row_security: false,
		forced: false,
		policies: 0,
		policy: None,
	}
}

fn observed<const N: usize>(tables: [(&str, Observed); N]) -> BTreeMap<String, Observed> {
	tables
		.into_iter()
		.map(|(name, table)| (name.to_owned(), table))
		.collect()
}

const LIST: &[Table] = &[
	table("app", "owned", Classification::TenantOwned),
	table("app", "wide", Classification::DeploymentWide),
];
