use super::*;
use crate::registry::EntityRef;
use rstest::rstest;
use serde_json::json;

fn template() -> Template {
	Template {
		title: "GitHub CI duty".into(),
		goal: GoalText::parse("Fix failing CI runs on main.").unwrap(),
		trigger: Trigger::Webhook {},
		instruction: "Add the URL as a workflow_run webhook in GitHub.".into(),
	}
}

#[test]
fn a_template_leaves_bindings_and_input_in_the_original_workspace() {
	let original = template();
	let mut definition = original
		.definition(
			Bindings {
				roster: serde_json::from_value(
					serde_json::json!([{"agent":{"agent_id":"reader","agent_version":"1.0.0"},"count":1}]),
				)
				.unwrap(),
				connection_id: Some(Uuid::from_u128(7).into()),
				filter_script_tool_id: Some(Uuid::from_u128(9)),
				poll_script_tool_id: None,
			},
			DateTime::UNIX_EPOCH,
		)
		.unwrap();
	definition
		.input
		.insert("private".into(), json!("internal instructions"));
	let exported = Template::from_duty(&definition, original.instruction.clone()).unwrap();
	assert_eq!(exported, original);
	let installed = exported
		.definition(
			Bindings {
				roster: serde_json::from_value(
					serde_json::json!([{"agent":{"agent_id":"reader","agent_version":"1.0.0"},"count":1}]),
				)
				.unwrap(),
				..Default::default()
			},
			DateTime::UNIX_EPOCH,
		)
		.unwrap();
	assert!(installed.input.is_empty());
	assert!(installed.connection_id.is_none());
	assert!(installed.filter_script_tool_id.is_none());
}

#[rstest]
#[case::subject_credential("token = 'aidash_subject_acme_0123456789abcdefghijklmnop'", true)]
#[case::github(
	"curl -H 'Authorization: token ghp_0123456789abcdefABCDEF0123456789abcd'",
	true
)]
#[case::github_fine_grained("GITHUB=github_pat_11ABCDEFG0123456789_abcdefghijklmnop", true)]
#[case::aws("AKIAIOSFODNN7EXAMPLE", true)]
// Assembled at run time so the source holds no token-shaped literal (push protection).
#[case::slack(concat!("xox", "b-123456789012-1234567890123-abcdefghijklmnop"), true)]
#[case::anthropic("sk-ant-api03-abcdefghijklmnopqrstuvwxyz", true)]
#[case::private_key("-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n", true)]
#[case::prose("Create a ghp_ token and store it as a Tenant secret.", false)]
#[case::short_tail("AKIA keys are AWS access key ids", false)]
#[case::inside_a_word("the value is notghp_0123456789abcdefABCDEF here", false)]
#[case::environment("token = os.environ['GITHUB_TOKEN']", false)]
fn a_credential_written_into_text_looks_secret(#[case] text: &str, #[case] secret: bool) {
	assert_eq!(secret_like(text), secret, "{text}");
}

#[rstest]
#[case::goal(|t: &mut Template| t.goal = GoalText::parse("use AKIAIOSFODNN7EXAMPLE").unwrap())]
#[case::instruction(|t: &mut Template| t.instruction = "secret: ghs_0123456789abcdefABCDEF0123".into())]
#[case::topic(|t: &mut Template| t.trigger = Trigger::WorkspaceEvent { topic: "ghs_0123456789abcdefABCDEF0123".into() })]
fn a_template_with_a_credential_is_refused(#[case] change: fn(&mut Template)) {
	let mut template = template();
	change(&mut template);
	assert!(
		template
			.validate()
			.unwrap_err()
			.to_string()
			.contains("carries no secrets")
	);
}

#[rstest]
fn a_package_carries_the_template_and_nothing_else() {
	// Arrange
	let template = template();
	// Act
	let package = template
		.package(Listing {
			package_id: "github-ci-duty",
			version: "1.0.0",
			author: "Acme",
			description: "",
		})
		.unwrap();
	// Assert
	assert_eq!(package.entity.kind, KIND);
	assert_eq!(package.entity.name["en"], "GitHub CI duty");
	assert_eq!(
		package.entity.description["en"],
		"Fix failing CI runs on main."
	);
	assert!(package.permissions.is_empty() && package.secrets.is_empty());
	assert_eq!(Template::from_package(&package).unwrap(), template);
}

#[rstest]
#[case::not_semver("1.0", "github-ci-duty", "Acme", "")]
#[case::bad_package_id("1.0.0", "github ci", "Acme", "")]
#[case::no_author("1.0.0", "github-ci-duty", " ", "")]
#[case::secret_description(
	"1.0.0",
	"github-ci-duty",
	"Acme",
	"uses ghp_0123456789abcdefABCDEF0123456789abcd"
)]
fn a_package_listing_is_checked(
	#[case] version: &str,
	#[case] package_id: &str,
	#[case] author: &str,
	#[case] description: &str,
) {
	assert!(
		template()
			.package(Listing {
				package_id,
				version,
				author,
				description,
			})
			.is_err()
	);
}

#[rstest]
#[case("webhook_secret")]
#[case("requester_identity_id")]
#[case("connection_id")]
#[case("filter_script_tool_id")]
fn a_package_whose_template_names_a_secret_like_field_is_refused(#[case] field: &str) {
	let mut package = template()
		.package(Listing {
			package_id: "github-ci-duty",
			version: "1.0.0",
			author: "Acme",
			description: "",
		})
		.unwrap();
	package.entity.config[field] = json!(Uuid::nil());
	assert!(Template::from_package(&package).is_err());
}

#[rstest]
fn a_package_that_names_workspace_secrets_is_refused() {
	let mut package = template()
		.package(Listing {
			package_id: "github-ci-duty",
			version: "1.0.0",
			author: "Acme",
			description: "",
		})
		.unwrap();
	package.secrets = vec!["GITHUB_TOKEN".into()];
	assert!(Template::from_package(&package).is_err());
}

fn version(package_id: &str, version: &str) -> crate::marketplace::Version {
	crate::marketplace::Version {
		key: format!("{package_id}@{version}"),
		workspace_id: Uuid::from_u128(1).into(),
		package_id: package_id.into(),
		version: version.into(),
		kind: KIND.into(),
		publisher: "alice".into(),
		source: EntityRef {
			id: package_id.into(),
			version: version.into(),
		},
		manifest_source: String::new(),
		digest: String::new(),
		dependencies: vec![],
		lineage: Default::default(),
	}
}

#[rstest]
#[case(version("github-ci-duty", "1.1.0"), true)]
#[case(version("github-ci-duty", "1.0.0"), false)]
#[case(version("github-ci-duty", "0.9.0"), false)]
#[case(version("gmail-triage", "2.0.0"), false)]
fn a_later_version_of_the_same_template_supersedes_it(
	#[case] candidate: crate::marketplace::Version,
	#[case] newer: bool,
) {
	let source = Source::of(&version("github-ci-duty", "1.0.0"), Some(Uuid::nil()));
	assert_eq!(source.superseded_by(&candidate), newer);
	assert_eq!(source.shown().install_key, None);
}
