//! Migration ownership in dependency order.
use reinhardt::installed_apps;

pub const APP_LABELS: [&str; 5] = [
	"workspaces",
	"identity",
	"registry",
	"execution",
	"knowledge",
];
installed_apps! {
	workspaces: "workspaces",
	identity: "identity",
	registry: "registry",
	execution: "execution",
	knowledge: "knowledge",
}
