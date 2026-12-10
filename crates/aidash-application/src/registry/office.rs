//! Tenant-owned Office Skills preinstalled at creation. The execution image carries the assets.
use crate::{Result, ports::registry::DefinitionWriter};
use aidash_domain::registry::{Entry, rules};
use serde_json::json;

const VERSION: &str = "1.0.0";
const UPSTREAM: &str = "6e83444ffacecd38b93d1be8381967de84a427f6";
const LICENSE: &str = include_str!("office/LICENSE.txt");

const SKILLS: [(&str, &str, &str, &str); 3] = [
	(
		"anthropic-office.pptx",
		"pptx",
		"PowerPoint",
		include_str!("office/pptx.md"),
	),
	(
		"anthropic-office.docx",
		"docx",
		"Word",
		include_str!("office/docx.md"),
	),
	(
		"anthropic-office.xlsx",
		"xlsx",
		"Excel",
		include_str!("office/xlsx.md"),
	),
];

pub async fn preinstall(scope: &mut dyn DefinitionWriter) -> Result<()> {
	for entry in declarations() {
		rules::validate_metadata(&entry, false)?;
		rules::validate_skill(&entry)?;
		scope.insert_definition(&entry).await?;
	}
	Ok(())
}

fn declarations() -> impl Iterator<Item = Entry> {
	SKILLS.into_iter().map(|(id, extension, name, upstream)| {
		let path = format!("/opt/aidash/office/{UPSTREAM}/{extension}");
		let instructions = format!(
			"# Using this Skill in Aidash\n\n\
			Use this Skill in a Scratch Space with an approved command capability. \
			The upstream Skill directory is `{path}`. Resolve every relative Skill script, \
			reference, or schema path below against that directory. Keep inputs, generated \
			scripts, and outputs under the Scratch Space. Use the preinstalled Office \
			dependencies and do not run `npm install`. For Node generators use CommonJS; \
			`NODE_PATH` already points to `/opt/aidash/office/node_modules`. \
			Use the file delivery capability to attach the editable file and any verified \
			proof. If the Skill directory is absent, report that the Scratch Space needs \
			an execution image carrying this Office Skill revision.\n\n{upstream}"
		);
		Entry {
			binding_normalization: None,
			installation: None,
			id: id.into(),
			version: VERSION.into(),
			kind: "skill".into(),
			name: [("en".into(), format!("{name} (Anthropic, Apache-2.0)"))].into(),
			description: [(
				"en".into(),
				format!(
					"Create, read, edit, and verify {name} (.{extension}) files using Anthropic's Apache-2.0 Skill and an Office-capable Scratch Space."
				),
			)]
			.into(),
			capabilities: vec![],
			tags: vec!["office".into(), "preinstalled".into()],
			languages: vec![],
			schema: json!({}),
			config: json!({
				"instructions": instructions,
				"license": "Apache-2.0",
				"files": [{
					"path": "LICENSE.txt",
					"content": LICENSE,
				}],
			}),
		}
	})
}
