use super::*;
use rstest::rstest;
use std::collections::BTreeSet;

fn alias(plugin: &str, server: &str, tool: &str) -> String {
	model_alias(&plugin_name(plugin), &server_name(server), tool)
}

#[rstest]
#[case::plain("demo", "srv", "search", "demo__srv__search")]
#[case::hyphen_and_underscore(
	"my-plugin",
	"my_srv",
	"get-item_v2",
	"my-plugin__my_srv__get-item_v2"
)]
#[case::plugin_dots("my.plugin", "srv", "t", "my_plugin__srv__t")]
#[case::server_dots("demo", "a.b", "t", "demo__a_b__t")]
#[case::tool_punctuation("demo", "srv", "get file/v2:x", "demo__srv__get_file_v2_x")]
#[case::one_underscore_per_character("demo", "srv", "ノート", "demo__srv_____")]
#[case::empty_tool("demo", "srv", "", "demo__srv__")]
fn characters_outside_the_allowed_set_become_underscores(
	#[case] plugin: &str,
	#[case] server: &str,
	#[case] tool: &str,
	#[case] expected: &str,
) {
	assert_eq!(alias(plugin, server, tool), expected);
}

#[test]
fn truncated_aliases_that_share_a_prefix_stay_distinct() {
	let shared = "x".repeat(60);
	let aliases: BTreeSet<_> = ["a", "b", "ab"]
		.iter()
		.map(|suffix| alias("demo", "srv", &format!("{shared}{suffix}")))
		.collect();
	assert_eq!(aliases.len(), 3);
	assert!(aliases.iter().all(|alias| alias.len() == 64));
}
