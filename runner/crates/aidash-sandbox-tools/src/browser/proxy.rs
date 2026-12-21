use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use tokio::{
	io::{AsyncBufReadExt, BufReader},
	net::{TcpListener, TcpStream},
};

pub const VARIABLES: [&str; 9] = [
	"HTTPS_PROXY",
	"https_proxy",
	"HTTP_PROXY",
	"http_proxy",
	"ALL_PROXY",
	"all_proxy",
	"NO_PROXY",
	"no_proxy",
	"NODE_USE_ENV_PROXY",
];

fn gateway() -> Result<(String, String)> {
	for key in &VARIABLES[..4] {
		let Ok(url) = std::env::var(key) else {
			continue;
		};
		if let Some((credential, addr)) = url
			.split_once("://")
			.and_then(|(_, v)| v.strip_prefix("aidash:"))
			.and_then(|v| v.split_once('@'))
			&& !credential.is_empty()
			&& credential.is_ascii()
		{
			let addr = addr.trim_end_matches('/');
			if addr
				.rsplit_once(':')
				.is_some_and(|(host, p)| !host.is_empty() && p.parse::<u16>().is_ok())
			{
				return Ok((addr.into(), STANDARD.encode(format!("aidash:{credential}"))));
			}
		}
	}
	Err("the Run has no Egress proxy credential".into())
}

pub async fn start() -> Result<u16> {
	let (addr, auth) = gateway()?;
	let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
	let port = listener.local_addr()?.port();
	tokio::spawn(async move {
		while let Ok((client, _)) = listener.accept().await {
			let (addr, auth) = (addr.clone(), auth.clone());
			tokio::spawn(async move {
				let mut client = BufReader::new(client);
				match connect(&mut client, &addr, &auth).await {
					Ok(mut upstream) => {
						// Drop both sockets on disconnect, even if the peer is idle.
						let (mut reader, mut writer) = tokio::io::split(client);
						let (mut up_read, mut up_write) = upstream.split();
						tokio::select! {
							_ = tokio::io::copy(&mut reader, &mut up_write) => (),
							_ = tokio::io::copy(&mut up_read, &mut writer) => (),
						}
					}
					Err(_) => {
						let reply = b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
						let _ = client.write_all(reply).await;
					}
				}
			});
		}
	});
	Ok(port)
}

pub async fn head(stream: &mut BufReader<TcpStream>) -> Result<Vec<u8>> {
	let mut bytes = vec![];
	let mut input = stream.take(65536);
	while !bytes.ends_with(b"\r\n\r\n") {
		if input.read_until(b'\n', &mut bytes).await? == 0 {
			return Err("incomplete head".into());
		}
	}
	Ok(bytes)
}

fn rewrite(bytes: &[u8], auth: &str) -> Result<Vec<u8>> {
	let mut lines = bytes
		.strip_suffix(b"\r\n\r\n")
		.ok_or("head")?
		.split(|b| *b == b'\n')
		.map(|l| l.strip_suffix(b"\r").unwrap_or(l));
	let line = lines.next().ok_or("line")?;
	let parts: Vec<_> = line.split(|b| *b == b' ').collect();
	if parts.len() != 3 || parts.iter().any(|v| v.is_empty()) {
		return Err("line".into());
	}
	let mut out = line.to_vec();
	for header in lines {
		let key = header
			.split(|b| *b == b':')
			.next()
			.unwrap_or_default()
			.trim_ascii();
		if !["proxy-authorization", "proxy-connection", "connection"]
			.iter()
			.any(|k| key.eq_ignore_ascii_case(k.as_bytes()))
		{
			out.extend(b"\r\n");
			out.extend(header);
		}
	}
	out.extend(format!("\r\nProxy-Authorization: Basic {auth}\r\n").as_bytes());
	if !parts[0].eq_ignore_ascii_case(b"CONNECT") {
		out.extend(b"Connection: close\r\n")
	}
	out.extend(b"\r\n");
	Ok(out)
}

async fn connect(client: &mut BufReader<TcpStream>, addr: &str, auth: &str) -> Result<TcpStream> {
	let bytes = timeout(Duration::from_secs(30), head(client)).await??;
	let request = rewrite(&bytes, auth)?;
	let mut upstream = timeout(Duration::from_secs(15), TcpStream::connect(addr)).await??;
	upstream.write_all(&request).await?;
	Ok(upstream)
}

#[test]
fn plain_http_replaces_hop_headers_and_refuses_incomplete_requests() {
	let request=b"GET http://example.org/ HTTP/1.1\r\nConnection: keep-alive\r\nProxy-Connection: keep-alive\r\nproxy-authorization: bad\r\n\r\n";
	assert_eq!(rewrite(request,"test").unwrap(),b"GET http://example.org/ HTTP/1.1\r\nProxy-Authorization: Basic test\r\nConnection: close\r\n\r\n");
	assert!(rewrite(b"BAD\r\n\r\n", "test").is_err());
	assert!(rewrite(&request[..request.len() - 1], "test").is_err());
}
