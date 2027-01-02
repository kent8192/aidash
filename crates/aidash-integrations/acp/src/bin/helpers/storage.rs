//! Session archives and typed credential handoff for authentication jobs.

use std::{
	error::Error,
	fs::{self, DirBuilder},
	io,
	os::unix::fs::DirBuilderExt,
	path::{Path, PathBuf},
};

use aidash_acp::{
	antigravity_auth::{
		parse_antigravity_bundle, read_antigravity_token, zeroize_and_unlink_antigravity_token,
	},
	beneath::{Entry, remove},
	process::{Harness, JobOutcome, JobRequest},
};
use aidash_runner_protocol::job::OAuthCredentialUpload;
use serde::Deserialize;

use super::{
	archive::{Kept, SESSION, WORK},
	client::{ControlClient, Failure, Patience},
	pod::Directories,
};

/// Deserialize only the fields the broker needs. Never forward a vendor
/// response, an unknown account field or other HOME contents.
fn credential(home: &Path) -> io::Result<OAuthCredentialUpload> {
	#[derive(Deserialize)]
	struct Credentials {
		#[serde(rename = "claudeAiOauth")]
		login: Login,
		account_label: Option<String>,
	}
	#[derive(Deserialize)]
	#[serde(rename_all = "camelCase")]
	struct Login {
		access_token: String,
		refresh_token: String,
		expires_at: i64,
		scopes: Vec<String>,
	}
	let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid Claude credential");
	let file = Entry::find(home, ".claude/.credentials.json", false)?.open()?;
	if file.metadata()?.len() > 1 << 20 {
		return Err(invalid());
	}
	let Credentials {
		login,
		account_label,
	} = serde_json::from_reader(file).map_err(|_| invalid())?;
	if login.access_token.is_empty() || login.refresh_token.is_empty() || login.expires_at <= 0 {
		return Err(invalid());
	}
	Ok(OAuthCredentialUpload {
		access_token: login.access_token,
		refresh_token: login.refresh_token,
		expires_at_ms: login.expires_at,
		scopes: login.scopes,
		account_label,
	})
}

/// Where the archives are. `GET` restores one and `PUT` saves it.
#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct Archives {
	session_archive_url: Option<String>,
	work_archive_url: Option<String>,
}

impl Archives {
	/// Leave out what the job has no use for: only a prompt works in `/work`, and
	/// a sign-in has no session.
	pub(crate) fn used_by(self, request: &JobRequest) -> Self {
		let is_prompt = matches!(request, JobRequest::Prompt { .. });
		let has_session = is_prompt || matches!(request, JobRequest::RecoverHistory { .. });
		Self {
			session_archive_url: self.session_archive_url.filter(|_| has_session),
			// The Runner owns live Scratch restore and checkpointing.
			work_archive_url: self
				.work_archive_url
				.filter(|_| is_prompt && std::env::var_os("AIDASH_ACP_GUEST_EXEC").is_none()),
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
		let (continued, _) = tokio::try_join!(
			fetch(&self.archives.session_archive_url, session, SESSION),
			fetch(&self.archives.work_archive_url, work, WORK),
		)?;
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
		bundle_base_generation: Option<i64>,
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
		} = &self.archives;
		if matches!(request, JobRequest::Authenticate | JobRequest::Renew)
			&& matches!(outcome, JobOutcome::Authenticated)
		{
			match self.harness {
				Harness::ClaudeCode => {
					let upload = credential(profile)?;
					self.control.upload_credential(&upload, patience).await?;
				}
				Harness::Antigravity => {
					let raw = read_antigravity_token(profile)?;
					let upload = parse_antigravity_bundle(&raw, bundle_base_generation)?;
					let uploaded = self.control.upload_auth_bundle(&upload, patience).await;
					let _ = zeroize_and_unlink_antigravity_token(profile);
					uploaded?;
				}
				Harness::Codex => {}
			}
			return Ok(Vec::new());
		}
		let session = async {
			let Some(url) = session_archive_url else {
				return Ok(());
			};
			self.control
				.save(
					url,
					session,
					SESSION,
					&[PathBuf::from("home")],
					Some((profile, self.harness)),
					patience,
				)
				.await
		};
		let work = async {
			match work_archive_url {
				Some(url) => {
					self.control
						.save(url, work, WORK, skills, None, patience)
						.await
				}
				None => Ok(()),
			}
		};
		let (session, work) = tokio::join!(session, work);
		let mut lost = Vec::new();
		for (name, saved) in [("session", session), ("work", work)] {
			if let Err(failure) = saved {
				eprintln!("could not save the {name} archive: {failure}");
				lost.push(name);
			}
		}
		Ok(lost)
	}

	/// Restore link-free session data before any guest process starts.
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
