//! Reevaluate a retained inventory without downloading or executing its subject.
use crate::{Error, Result};
use aidash_domain::dependency_policy::{Decision, Evidence, Policy};

pub(super) const NAME: &str = "dependency-policy";

fn read(path: &str) -> Result<Policy> {
	Ok(Policy::parse(&std::fs::read_to_string(path)?)?)
}

pub(super) fn execute(args: &[String]) -> Result<()> {
	match args {
		[action, deployment, tenant] if action=="export" => {
			print!("{}", read(deployment)?.tighten(read(tenant)?).export()?);
			Ok(())
		}
		[action, deployment, tenant, evidence] if action=="check" => {
			let policy=read(deployment)?.tighten(read(tenant)?);
			let evidence:Evidence=serde_json::from_reader(std::io::BufReader::new(std::fs::File::open(evidence)?))?;
			let evaluation=policy.evaluate(&evidence, chrono::Utc::now());
			println!("{}",serde_json::to_string_pretty(&evaluation)?);
			if evaluation.decision != Decision::Allow {
				return Err(Error::Invalid("Dependency evidence does not permit automatic use".into()))
			}
			Ok(())
		}
		_=>Err(Error::Invalid("Expected dependency-policy export DEPLOYMENT.toml TENANT.toml or dependency-policy check DEPLOYMENT.toml TENANT.toml EVIDENCE.json".into()))
	}
}
