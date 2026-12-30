//! What a Run keeps between its jobs: the person's sign-in, the harness's
//! sessions and the agent's Scratch Space (ADR 0279).

use std::{
	error::Error,
	fs::{self, DirBuilder},
	io,
	os::unix::fs::DirBuilderExt,
	path::{Path, PathBuf},
};

use aidash_acp::{
	beneath::remove,
	process::{Harness, JobOutcome, JobRequest},
};
use reqwest::StatusCode;
use serde::Deserialize;

use super::{
	archive::{Kept, PROFILE, SESSION, WORK},
	client::{ControlClient, Failure, Patience},
	pod::Directories,
};

/// Aidash has a newer sign-in, or another job holds the profile, by the time a
/// prompt saves the one it used.
const SUPERSEDED: [&str; 2] = ["PROFILE_GENERATION_STALE", "PROFILE_CHECKOUT_LEASE_HELD"];

/// Where the archives are. `GET` restores one and `PUT` saves it.
#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct Archives {
	session_archive_url: Option<String>,
	work_archive_url: Option<String>,
	pub(crate) profile_archive_url: Option<String>,
	/// Whether a prompt saves the sign-in that the harness renewed.
	profile_writable: bool,
}

impl Archives {
	/// Leave out what the job has no use for: only a prompt works in `/work`, and
	/// a sign-in has no session.
	pub(crate) fn used_by(self, request: &JobRequest) -> Self {
		let is_prompt = matches!(request, JobRequest::Prompt { .. });
		let has_session = is_prompt || matches!(request, JobRequest::RecoverHistory { .. });
		Self {
			session_archive_url: self.session_archive_url.filter(|_| has_session),
			work_archive_url: self.work_archive_url.filter(|_| is_prompt),
			..self
		}
	}
}

pub(crate) struct Storage<'a> {
	pub(crate) control: &'a ControlClient,
	pub(crate) directories: &'a Directories,
	pub(crate) harness: Harness,
	pub(crate) archives: Archives,
}

impl Storage<'_> {
	/// Bring back what earlier jobs left.
	pub(crate) async fn restore(
		&self,
		request: &JobRequest,
		patience: Patience,
	) -> Result<(), Box<dyn Error>> {
		let Directories {
			profile,
			session,
			work,
			..
		} = self.directories;
		let fetch = async |url: &Option<String>, root: &Path, kept: Kept| match url {
			Some(url) => self.control.restore(url, root, kept, patience).await,
			None => Ok(false),
		};
		let (signed_in, continued, _) = tokio::try_join!(
			fetch(&self.archives.profile_archive_url, profile, PROFILE),
			fetch(&self.archives.session_archive_url, session, SESSION),
			fetch(&self.archives.work_archive_url, work, WORK),
		)?;
		if !signed_in
			&& self.archives.profile_archive_url.is_some()
			&& !matches!(request, JobRequest::Authenticate)
		{
			return Err("Aidash named a sign-in and has none".into());
		}
		let continues = matches!(
			request,
			JobRequest::Prompt {
				session: Some(_),
				..
			} | JobRequest::RecoverHistory { .. }
		);
		if continues && !continued {
			return Err("Aidash has no archive of the session to continue".into());
		}
		self.copy_home_sessions(&session.join("home"), profile)?;
		Ok(())
	}

	/// Save what this job leaves, and name what did not reach Aidash. `skills`
	/// are written anew for every turn, so they are no part of it.
	pub(crate) async fn save(
		&self,
		request: &JobRequest,
		outcome: &JobOutcome,
		skills: &[PathBuf],
		patience: Patience,
	) -> Result<Vec<&'static str>, Failure> {
		let Directories {
			profile,
			session,
			work,
			..
		} = self.directories;
		let Archives {
			session_archive_url,
			work_archive_url,
			profile_archive_url,
			profile_writable,
		} = &self.archives;
		let signs_in = matches!(request, JobRequest::Authenticate);
		let keeps_sign_in = match outcome {
			JobOutcome::Authenticated => true,
			JobOutcome::Failed { .. } => false,
			_ => matches!(request, JobRequest::Prompt { .. }) && *profile_writable,
		};

		// The sessions below `HOME` go with the session's archive, not with the
		// sign-in, whatever becomes of either.
		let collected = match session_archive_url {
			Some(_) => self.copy_home_sessions(profile, &session.join("home")),
			None => Ok(()),
		};
		let session = async {
			let Some(url) = session_archive_url else {
				return Ok(());
			};
			collected?;
			self.control
				.save(url, session, SESSION, &[], patience)
				.await
		};
		let work = async {
			match work_archive_url {
				Some(url) => self.control.save(url, work, WORK, skills, patience).await,
				None => Ok(()),
			}
		};
		let profile = async {
			let Some(url) = profile_archive_url.as_ref().filter(|_| keeps_sign_in) else {
				return Ok(());
			};
			for sessions in self.harness.home_session_directories() {
				remove(&profile.join(sessions))?;
			}
			let saved = self
				.control
				.save(url, profile, PROFILE, &[], patience)
				.await;
			match saved {
				Err(Failure::Refused {
					status: StatusCode::CONFLICT,
					code: Some(code),
					..
				}) if !signs_in && SUPERSEDED.contains(&&*code) => Ok(()),
				saved => saved,
			}
		};
		let (session, work, profile) = tokio::join!(session, work, profile);
		if signs_in {
			// A sign-in exists to be saved, so it fails with that.
			return profile.map(|()| Vec::new());
		}
		let mut lost = Vec::new();
		for (name, saved) in [("session", session), ("work", work), ("profile", profile)] {
			if let Err(failure) = saved {
				eprintln!("could not save the {name} archive: {failure}");
				lost.push(name);
			}
		}
		Ok(lost)
	}

	/// Copy the sessions that the harness keeps below `HOME`.
	fn copy_home_sessions(&self, from: &Path, to: &Path) -> io::Result<()> {
		for sessions in self.harness.home_session_directories() {
			let (from, to) = (from.join(sessions), to.join(sessions));
			if fs::symlink_metadata(&from).is_ok_and(|found| found.is_dir()) {
				remove(&to)?;
				copy_tree(&from, &to)?;
			}
		}
		Ok(())
	}
}

/// Copy regular files and directories, and no links.
fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
	DirBuilder::new().mode(0o700).recursive(true).create(to)?;
	for entry in fs::read_dir(from)? {
		let entry = entry?;
		let kind = entry.file_type()?;
		let to = to.join(entry.file_name());
		if kind.is_dir() {
			copy_tree(&entry.path(), &to)?;
		} else if kind.is_file() {
			fs::copy(entry.path(), to)?;
		}
	}
	Ok(())
}
