use super::*;
use tokio::{io::BufReader, net::TcpStream};

pub async fn get(port: u16, path: &str, seconds: u64) -> Result<Vec<u8>> {
	timeout(Duration::from_secs(seconds), async {
		let mut stream = BufReader::new(TcpStream::connect(("127.0.0.1", port)).await?);
		stream
			.write_all(
				format!(
					"GET /json/{path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
				)
				.as_bytes(),
			)
			.await?;
		let head = proxy::head(&mut stream).await?;
		let headers = std::str::from_utf8(&head)?;
		if headers.split_whitespace().nth(1) != Some("200") {
			return Err("CDP".into());
		}
		let len = headers
			.lines()
			.find_map(|l| {
				l.split_once(':')
					.filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))
					.and_then(|(_, v)| v.trim().parse::<u64>().ok())
			})
			.unwrap_or(4 << 20);
		let mut data = vec![];
		stream.take(len.min(4 << 20)).read_to_end(&mut data).await?;
		Ok(data)
	})
	.await?
}

pub async fn cap(dir: &Path, port: u16) -> Result<usize> {
	let file = dir.join("tabs.json");
	let mut order: Vec<String> =
		serde_json::from_slice(&fs::read(&file).unwrap_or_default()).unwrap_or_default();
	let targets: Vec<Value> = serde_json::from_slice(&get(port, "list", 5).await?)?;
	let current: Vec<_> = targets
		.iter()
		.filter(|t| t["type"] == "page")
		.filter_map(|t| t["id"].as_str())
		.collect();
	order.retain(|id| current.contains(&id.as_str()));
	for id in current {
		if !order.iter().any(|old| old == id) {
			order.push(id.into())
		}
	}
	for id in order.iter().skip(5) {
		if !(1..=64).contains(&id.len()) || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
			return Err("invalid target".into());
		}
		get(port, &format!("close/{id}"), 5).await?;
	}
	let closed = order.len().saturating_sub(5);
	order.truncate(5);
	atomic(&file, &serde_json::to_string(&order)?)?;
	Ok(closed)
}
