//! The Preview gateway outlives a failed accept (#743), with its real
//! authority over a PostgreSQL store. Running out of file descriptors is the
//! real way to fail an accept, and it affects the whole process, so this test
//! has a binary to itself and must stay the only test in it.
#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
#[allow(unused_imports)]
use aidash_server_test_support::fixtures as common;

use aidash_domain::preview::{COOKIE, PreviewLabel};
use std::{fs::File, net::SocketAddr, time::Duration};
use tokio::{
	io::{AsyncReadExt, AsyncWriteExt},
	net::{TcpListener, TcpSocket, TcpStream},
};

/// Longer than the gateway's wait between tries, so accept fails more than once.
const OUT_OF_DESCRIPTORS: Duration = Duration::from_millis(1500);

/// Lower the soft descriptor limit, so filling the table is quick, while
/// leaving room above every descriptor the fixture already holds.
fn lower_descriptor_limit() {
	let probe = File::open("/dev/null").unwrap();
	let highest = std::os::fd::AsRawFd::as_raw_fd(&probe) as libc::rlim_t;
	drop(probe);
	let mut limit = libc::rlimit {
		rlim_cur: 0,
		rlim_max: 0,
	};
	// SAFETY: both calls only read or write the local struct passed to them.
	unsafe {
		assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit), 0);
		limit.rlim_cur = limit.rlim_cur.min((highest + 256).max(1024));
		assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &limit), 0);
	}
}

/// Open files until the process may open no more, and hold them.
fn fill_descriptor_table() -> Vec<File> {
	let mut held = Vec::new();
	loop {
		match File::open("/dev/null") {
			Ok(file) => held.push(file),
			Err(error) if error.raw_os_error() == Some(libc::EMFILE) => return held,
			Err(error) => panic!("expected to run out of descriptors: {error}"),
		}
	}
}

/// A viewer request for a preview the store does not know. File previews are
/// retired, so the gateway asks the store and answers 404 rather than a 500:
/// the database answered and the request reached it through the gateway.
async fn status_line(mut stream: TcpStream, host: &str) -> String {
	stream
		.write_all(
			format!(
				"GET / HTTP/1.1\r\nHost: {host}\r\nCookie: {COOKIE}={}\r\nConnection: close\r\n\r\n",
				"v".repeat(43)
			)
			.as_bytes(),
		)
		.await
		.unwrap();
	let mut response = Vec::new();
	tokio::time::timeout(Duration::from_secs(20), stream.read_to_end(&mut response))
		.await
		.expect("the gateway should answer")
		.unwrap();
	let response = String::from_utf8_lossy(&response);
	response.lines().next().unwrap_or_default().to_owned()
}

#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_preview_gateway_outlives_running_out_of_descriptors(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: common::RuntimeFixture,
) {
	let (f, url, schema) = runtime.parts();
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let address: SocketAddr = listener.local_addr().unwrap();
	let (stop, stopping) = tokio::sync::watch::channel(false);
	let pool = sqlx::PgPool::connect(&common::with_login(&url, "aidash_preview"))
		.await
		.unwrap();
	let store =
		aidash_server::store::Store::from_gateway_pool(pool.into(), f.store.deployment.clone())
			.await
			.unwrap();
	let gateway = tokio::spawn(aidash_integrations::preview::serve(
		listener,
		aidash_server::capabilities::preview_gateway_for_test(store, "localhost"),
		stopping,
	));
	let host = format!("{}.localhost", PreviewLabel::generate().unwrap().as_str());
	let unavailable = "HTTP/1.1 404 Not Found";

	// Arrange: an answer means the gateway and its store opened what they open.
	let first = TcpStream::connect(address).await.unwrap();
	assert_eq!(status_line(first, &host).await, unavailable);
	lower_descriptor_limit();
	// A socket made now can connect later without needing a new descriptor.
	let socket = TcpSocket::new_v4().unwrap();
	let held = fill_descriptor_table();

	// Act
	let waiting = socket.connect(address).await.unwrap();
	tokio::time::sleep(OUT_OF_DESCRIPTORS).await;

	// Assert: it kept going, and answers again once descriptors are free.
	if gateway.is_finished() {
		panic!(
			"the gateway stopped on a failed accept: {:?}",
			gateway.await
		);
	}
	drop(held);
	// A failed accept leaves the connection queued on Linux; macOS drops it.
	if cfg!(target_os = "linux") {
		assert_eq!(status_line(waiting, &host).await, unavailable);
	}
	let after = TcpStream::connect(address).await.unwrap();
	assert_eq!(status_line(after, &host).await, unavailable);
	stop.send_replace(true);
	gateway.await.unwrap().unwrap();
	common::cleanup(f, &url, &schema).await;
}
