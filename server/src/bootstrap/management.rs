//! Shared Reinhardt command driver for management and deployment entry points.
use super::build::{self, Build};
use crate::config::settings::{ProjectSettings, get_scoped_settings, get_settings};
#[cfg(feature = "commands-shell")]
use crate::config::shell::get_shell_config;
#[cfg(not(feature = "commands-shell"))]
use reinhardt::commands::execute_from_command_line_with_capabilities;
#[cfg(feature = "commands-shell")]
use reinhardt::commands::execute_from_command_line_with_capabilities_and_shell;
use reinhardt::commands::{CapabilityProvider, CargoCheckContext, command_error_exit_code};
use reinhardt::conf::settings::PendingSettings;
use reinhardt::conf::settings::builder::BuildError;
use reinhardt::conf::settings::scoped::ScopedSettings;
use std::path::PathBuf;
use std::process;

/// Worker stack of a debug build. Unoptimized poll frames on a Run's memory
/// recall path outgrow Tokio's 2 MiB default (#597); 16 MiB is the size at
/// which that path was measured to complete. Tests that guard a deep path
/// run it on this size (#645).
#[cfg(not(target_arch = "wasm32"))]
pub const DEBUG_WORKER_STACK_BYTES: usize = 16 * 1024 * 1024;

/// A claimed or delegated Run can overflow a release worker's 2 MiB stack.
/// Use the 8 MiB budget exercised by the integration tests.
#[cfg(not(target_arch = "wasm32"))]
const RELEASE_WORKER_STACK_BYTES: usize = 8 * 1024 * 1024;

/// Every settings load passes through the build's Offering check, so a command
/// refuses another build's Offering before it prepares any service.
struct ProjectProvider;

impl CapabilityProvider for ProjectProvider {
	type Settings = ProjectSettings;

	fn scoped_settings(&self) -> Result<ScopedSettings, BuildError> {
		let settings = get_scoped_settings()?;
		build::current().check(&settings)?;
		Ok(settings)
	}

	fn full_settings(&self) -> Result<PendingSettings<ProjectSettings>, BuildError> {
		build::current().check(&get_scoped_settings()?)?;
		get_settings()
	}
}

/// Leave thread sizing to the standard library when the operator sets `RUST_MIN_STACK`.
#[cfg(not(target_arch = "wasm32"))]
fn worker_stack_size(
	debug_assertions: bool,
	rust_min_stack: Option<&std::ffi::OsStr>,
) -> Option<usize> {
	if rust_min_stack.is_some() {
		None
	} else if debug_assertions {
		Some(DEBUG_WORKER_STACK_BYTES)
	} else {
		Some(RELEASE_WORKER_STACK_BYTES)
	}
}

/// Runs `body` on a dedicated OS thread with `stack_size` bytes when requested
/// (or inheriting `RUST_MIN_STACK` when `stack_size` is `None`), avoiding the
/// platform's fixed OS main-thread stack limit (e.g. 8 MiB on macOS) in debug
/// builds (#2126).
#[cfg(not(target_arch = "wasm32"))]
fn run_with_debug_stack<F>(use_dedicated_thread: bool, stack_size: Option<usize>, body: F)
where
	F: FnOnce() + Send + 'static,
{
	if !use_dedicated_thread {
		body();
		return;
	}
	let mut builder = std::thread::Builder::new().name("aidash-main".to_owned());
	if let Some(bytes) = stack_size {
		builder = builder.stack_size(bytes);
	}
	let result = builder
		.spawn(body)
		.expect("the management main thread starts")
		.join();
	if let Err(payload) = result {
		std::panic::resume_unwind(payload);
	}
}

/// The whole entry point of an `aidash` or `manage` binary of `build`.
/// `compatibility` makes a run without arguments serve, as `aidash` does.
#[cfg(not(target_arch = "wasm32"))]
pub fn main(build: &'static Build, compatibility: bool) {
	// A bounded PDF child of Page reading runs one job and exits (#312). It
	// starts no runtime, so its address space limit is left for parsing.
	if let Some(status) =
		aidash_integrations::research::pdf::child_main(&std::env::args().collect::<Vec<_>>())
	{
		process::exit(status);
	}
	build::install(build);
	// Listeners, proxied connections and database connections share one limit
	// on open files; a low soft limit runs it out first (#780).
	#[cfg(unix)]
	{
		if let Err(error) = aidash_runtime::open_files::raise_soft_limit() {
			eprintln!("Warning: the open file limit could not be raised: {error}");
		}
	}
	// Debug builds also poll the startup future on a dedicated thread with
	// the configured stack size (#2126). Release startup stays on the main thread.
	let stack_size = worker_stack_size(
		cfg!(debug_assertions),
		std::env::var_os("RUST_MIN_STACK").as_deref(),
	);
	run_with_debug_stack(cfg!(debug_assertions), stack_size, move || {
		let mut runtime = tokio::runtime::Builder::new_multi_thread();
		runtime.enable_all();
		if let Some(bytes) = stack_size {
			runtime.thread_stack_size(bytes);
		}
		runtime
			.build()
			.expect("the Tokio runtime starts")
			.block_on(async {
				reinhardt::commands::shell_runtime_hook();
				run(compatibility).await;
			});
	});
	// Flush the spans, logs and metrics still queued for OTLP export (#1428).
	crate::telemetry::shutdown();
}

/// Exit after flushing queued telemetry (#1428).
fn exit(code: i32) -> ! {
	crate::telemetry::shutdown();
	process::exit(code)
}

async fn run(compatibility: bool) {
	let build = build::current();
	let cargo_context = CargoCheckContext::from_launcher(
		PathBuf::from(build.manifest_dir).join("Cargo.toml"),
		Some(build.package.to_owned()),
		Some("manage".to_owned()),
	);
	let provider = ProjectProvider;

	let managed = crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::bootstrap::migrations::manage(outside, &provider).await
	}))
	.await;
	if let Some(result) = managed {
		if let Err(error) = result {
			eprintln!("Error: {error}");
			exit(command_error_exit_code(&error));
		}
		return;
	}

	if compatibility && std::env::args_os().len() == 1 {
		let registry = super::management_commands();
		let command = registry
			.get_capability("serve")
			.expect("serve is registered");
		let matches = command.cli().get_matches_from(["serve"]);
		let context = reinhardt::commands::CapabilityContext::prepare(
			"serve",
			&command.requirements(&matches),
			&provider,
		)
		.await;
		let result = match context {
			Ok(context) => command.execute(&matches, &context).await,
			Err(error) => Err(error),
		};
		if let Err(error) = result {
			eprintln!("Error: {error}");
			exit(command_error_exit_code(&error));
		}
		if let Err(error) = crate::config::startup::shutdown().await {
			eprintln!("Error: {error}");
			exit(1);
		}
		return;
	}

	// The command is selected before either settings provider runs.
	// Static commands resolve selected asset inputs; runtime commands
	// retain the full composed-settings validation path.
	#[cfg(feature = "commands-shell")]
	let result = execute_from_command_line_with_capabilities_and_shell(
		crate::bootstrap::management_commands(),
		provider,
		Some(cargo_context),
		get_shell_config(),
	)
	.await;
	#[cfg(not(feature = "commands-shell"))]
	let result = execute_from_command_line_with_capabilities(
		crate::bootstrap::management_commands(),
		provider,
		Some(cargo_context),
	)
	.await;

	let drained = crate::config::startup::shutdown().await;
	if let Err(error) = drained {
		eprintln!("Error: {error}");
		exit(1);
	}
	if let Err(e) = result {
		let exit_code = command_error_exit_code(e.as_ref());
		eprintln!("Error: {}", e);
		exit(exit_code);
	}
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
	use super::*;
	use std::ffi::OsStr;

	#[inline(never)]
	fn touch_stack_frames(remaining: usize, seed: u8) -> u8 {
		let mut buf = [seed; 64 * 1024];
		std::hint::black_box(&mut buf);
		if remaining == 0 {
			buf[0]
		} else {
			touch_stack_frames(remaining - 1, buf[0].wrapping_add(1))
		}
	}

	#[test]
	fn worker_stack_defaults_apply_only_when_rust_min_stack_is_unset() {
		assert_eq!(worker_stack_size(true, None), Some(16 * 1024 * 1024));
		assert_eq!(worker_stack_size(false, None), Some(8 * 1024 * 1024));
		let explicit = Some(OsStr::new("33554432"));
		assert_eq!(worker_stack_size(true, explicit), None);
		assert_eq!(worker_stack_size(false, explicit), None);
	}

	#[test]
	fn run_with_debug_stack_exceeds_default_8mib_main_thread_stack() {
		let result = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
		let out = std::sync::Arc::clone(&result);
		run_with_debug_stack(true, Some(DEBUG_WORKER_STACK_BYTES), move || {
			// 160 * 64 KiB = 10 MiB (> 8 MiB macOS default main-thread stack).
			let value = touch_stack_frames(160, 7);
			out.store(value, std::sync::atomic::Ordering::SeqCst);
		});
		assert_eq!(
			result.load(std::sync::atomic::Ordering::SeqCst),
			7u8.wrapping_add(160)
		);
	}

	#[test]
	fn run_with_debug_stack_uses_current_thread_when_disabled() {
		let caller = std::thread::current().id();
		let ran_on = std::sync::Arc::new(std::sync::Mutex::new(None));
		let out = std::sync::Arc::clone(&ran_on);
		run_with_debug_stack(false, None, move || {
			*out.lock().unwrap() = Some(std::thread::current().id());
		});
		assert_eq!(*ran_on.lock().unwrap(), Some(caller));
	}

	#[test]
	#[should_panic(expected = "boom")]
	fn run_with_debug_stack_propagates_panics() {
		run_with_debug_stack(true, Some(DEBUG_WORKER_STACK_BYTES), || {
			panic!("boom");
		});
	}
}
