//! Deployment roles and static utilities registered with Reinhardt's command driver.
use crate::{Error, bootstrap, config::startup::load_settings};
use async_trait::async_trait;
use reinhardt::commands::{
	CapabilityCommand, CapabilityContext, CapabilityRequirement, CommandError, CommandResult,
};

#[derive(Clone, Copy)]
enum Role {
	Serve,
	Server,
	Worker,
	PreviewGateway,
	EgressGateway,
}
struct RunNode(Role);

#[async_trait]
impl CapabilityCommand for RunNode {
	fn cli(&self) -> clap::Command {
		let (name, description) = match self.0 {
			Role::Serve => ("serve", "Run HTTP and background workers"),
			Role::Server => ("server", "Run the HTTP server without executing agent work"),
			Role::Worker => (
				"worker",
				"Run background workers without a management HTTP listener",
			),
			Role::EgressGateway => (
				"egress-gateway",
				"Run the Egress gateway apart from the API server",
			),
			Role::PreviewGateway => (
				"preview-gateway",
				"Run the Preview gateway apart from the API server",
			),
		};
		let command = clap::Command::new(name).about(description);
		if matches!(self.0, Role::Serve) {
			command.arg(
				clap::Arg::new("issuer-only")
					.long("issuer-only")
					.action(clap::ArgAction::SetTrue)
					.help(
						"Serve Workload enrolment without opening the application or its databases",
					),
			)
		} else {
			command
		}
	}
	fn requirements(&self, _: &clap::ArgMatches) -> Vec<CapabilityRequirement> {
		Vec::new()
	}
	async fn execute(&self, args: &clap::ArgMatches, _: &CapabilityContext) -> CommandResult<()> {
		async {
			let _ = tracing_subscriber::fmt()
				.with_env_filter(
					tracing_subscriber::EnvFilter::try_from_default_env()
						.unwrap_or_else(|_| "aidash=info".into()),
				)
				.try_init();
			// `pg_stat_activity` names which process holds a session (#1823).
			crate::database::labels::set_process(match self.0 {
				Role::Serve | Role::Server => "server",
				Role::Worker => "worker",
				Role::EgressGateway => "egress-gateway",
				Role::PreviewGateway => "preview-gateway",
			});
			// Each startup path confirms the migration state itself.
			let settings = load_settings()?;
			match self.0 {
				Role::Worker => super::worker::run(None).await,
				Role::Serve if args.get_flag("issuer-only") => {
					bootstrap::workload::issuer_only(&settings).await
				}
				Role::Serve => bootstrap::serve(settings, true).await,
				Role::Server => bootstrap::serve(settings, false).await,
				Role::PreviewGateway => bootstrap::preview_gateway(settings).await,
				Role::EgressGateway => bootstrap::egress_gateway(settings).await,
			}
		}
		.await
		.map_err(command_error)
	}
}

struct OpenApi;
#[async_trait]
impl CapabilityCommand for OpenApi {
	fn cli(&self) -> clap::Command {
		clap::Command::new("openapi").about("Export the public OpenAPI contract")
	}
	fn requirements(&self, _: &clap::ArgMatches) -> Vec<CapabilityRequirement> {
		Vec::new()
	}
	async fn execute(&self, _: &clap::ArgMatches, _: &CapabilityContext) -> CommandResult<()> {
		use reinhardt::commands::BaseCommand;
		BaseCommand::execute(&super::schema::ApiContract, &Default::default()).await
	}
}

struct CapabilityProfile;
#[async_trait]
impl CapabilityCommand for CapabilityProfile {
	fn cli(&self) -> clap::Command {
		clap::Command::new("capability-profile").about("Export the default capability profile")
	}
	fn requirements(&self, _: &clap::ArgMatches) -> Vec<CapabilityRequirement> {
		Vec::new()
	}
	async fn execute(&self, _: &clap::ArgMatches, _: &CapabilityContext) -> CommandResult<()> {
		println!(
			"{}",
			serde_json::to_string_pretty(&crate::capabilities::Profile::default())
				.map_err(Error::from)
				.map_err(command_error)?
		);
		Ok(())
	}
}

fn command_error(error: Error) -> CommandError {
	CommandError::ExecutionError(error.to_string())
}

pub fn commands() -> Vec<Box<dyn CapabilityCommand>> {
	vec![
		Box::new(RunNode(Role::Serve)),
		Box::new(RunNode(Role::Server)),
		Box::new(RunNode(Role::Worker)),
		Box::new(RunNode(Role::PreviewGateway)),
		Box::new(RunNode(Role::EgressGateway)),
		Box::new(OpenApi),
		Box::new(CapabilityProfile),
		Box::new(crate::activation::services::provision::ProvisionActivation),
	]
}

#[cfg(test)]
mod execution_pod_command_tests {
	#[test]
	fn ensure_requires_a_valid_space_id() {
		let registry = crate::bootstrap::management_commands();
		let command = registry
			.get_capability("execution-pod")
			.expect("execution-pod is registered");
		let cli = command.cli();
		assert!(cli.clone().try_get_matches_from(["execution-pod"]).is_err());
		assert!(
			cli.clone()
				.try_get_matches_from(["execution-pod", "ensure"])
				.is_err()
		);
		assert!(
			cli.clone()
				.try_get_matches_from(["execution-pod", "ensure", "--space", "invalid"])
				.is_err()
		);
		assert!(
			cli.try_get_matches_from([
				"execution-pod",
				"ensure",
				"--space",
				"018f47b1-eef5-7b39-b6cb-73699f612481",
				"--task",
				"018f47b1-eef5-7b39-b6cb-73699f612482",
			])
			.is_ok()
		);
	}
}
