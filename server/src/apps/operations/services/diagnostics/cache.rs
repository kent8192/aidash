//! Reduce authorized observations or export a Tenant-scoped query.
use crate::apps::execution::repositories::cache_report::Filters;
use aidash_domain::provider::cache::report::Builder;

/// CLI follows the existing diagnostics profiles. A second invocation with
/// --reduce accepts the authorized psql -At output on stdin and no credentials.
pub(super) fn document(
	matches: &clap::ArgMatches,
) -> reinhardt::commands::CommandResult<serde_json::Value> {
	use reinhardt::commands::CommandError::InvalidArguments;
	if matches.get_flag("reduce") {
		let mut builder = Builder::default();
		for line in std::io::stdin().lines() {
			let line =
				line.map_err(|_| InvalidArguments("could not read cache observations".into()))?;
			if line.trim().is_empty() {
				continue;
			}
			builder.add(
				serde_json::from_str(&line)
					.map_err(|_| InvalidArguments("invalid cache observation".into()))?,
			);
		}
		return Ok(serde_json::json!(builder.finish()));
	}
	let filters: Filters = matches
		.get_one::<String>("filter")
		.map(|s| serde_json::from_str(s))
		.transpose()
		.map_err(|_| InvalidArguments("invalid cache filter".into()))?
		.unwrap_or_default();
	let sql = filters
		.scoped_export()
		.map_err(|_| InvalidArguments("invalid cache filter or UTC date range".into()))?;
	Ok(serde_json::json!({"cache":sql}))
}
