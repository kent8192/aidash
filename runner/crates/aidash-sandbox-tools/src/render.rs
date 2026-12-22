use crate::{Command, Duration, Group, Result};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use std::{
	fs::{self, File},
	io::{Read, Seek},
	path::Path,
	process::Stdio,
};
use tokio::time::timeout;

const PAGE: u64 = 30;
// Debug builds can use a temporary sandbox layout for the Runner integration tests.
fn sandbox_path(path: &str) -> std::path::PathBuf {
	#[cfg(debug_assertions)]
	if let Some(root) = std::env::var_os("AIDASH_TEST_SANDBOX_ROOT") {
		return Path::new(&root).join(path.trim_start_matches('/'));
	}
	path.into()
}

pub async fn run(args: &[&str]) -> Value {
	match render(
		args,
		&sandbox_path("/references/original"),
		&sandbox_path("/work/page.png"),
	)
	.await
	{
		Ok(v) => v,
		Err(e) if e.is::<tokio::time::error::Elapsed>() => json!({"state":"page_timeout"}),
		Err(_) => json!({"state":"malformed"}),
	}
}

// Keep arbitrary text layers out of memory and the Runner stdout budget.
async fn execute(cmd: &mut Command, seconds: u64, limit: u64) -> Result<Option<Vec<u8>>> {
	let mut file = tempfile::tempfile()?;
	let mut process = Group::spawn(
		cmd.stdin(Stdio::null())
			.stderr(Stdio::null())
			.stdout(file.try_clone()?),
	)?;
	if !timeout(Duration::from_secs(seconds), process.0.wait())
		.await??
		.success()
	{
		return Ok(None);
	}
	file.rewind()?;
	let mut data = vec![];
	file.take(limit).read_to_end(&mut data)?;
	Ok(Some(data))
}

async fn render(args: &[&str], path: &Path, out: &Path) -> Result<Value> {
	let page = args.first().ok_or("page")?.parse::<i64>()?;
	let options: Value = match args.get(1) {
		Some(s) => serde_json::from_slice(&URL_SAFE_NO_PAD.decode(s.trim_end_matches('='))?)?,
		None => json!({}),
	};
	let visual = options
		.get("visual")
		.filter(|v| !v.is_null())
		.cloned()
		.unwrap_or(json!({}));
	let text = options["text_only"] == true;
	let mut magic = Vec::new();
	File::open(path)?.take(8).read_to_end(&mut magic)?;
	if magic.starts_with(b"%PDF-") {
		if visual != json!({}) {
			return Ok(json!({"state":"invalid_selector"}));
		}
		return pdf(path, page, out, text, PAGE).await;
	}
	if !magic.starts_with(b"PK") {
		return Ok(json!({"state":"unsupported"}));
	}
	let Some(kind) = office_kind(path)? else {
		return Ok(json!({"state":"unsupported"}));
	};
	if (kind != "xlsx"
		&& (visual["list_sheets"] == true
			|| ["sheet", "cell_range"]
				.iter()
				.any(|k| visual[k].as_str().is_some_and(|s| !s.is_empty()))))
		|| (kind != "pptx" && visual["include_hidden"] == true)
	{
		return Ok(json!({"state":"invalid_selector"}));
	}
	let tmp = tempfile::tempdir()?;
	let source = tmp.path().join(format!("document.{kind}"));
	std::os::unix::fs::symlink(path.canonicalize()?, &source)?;
	let exported = tmp.path().join("document.pdf");
	let mut cmd = Command::new("/usr/bin/python3");
	cmd.env("HOME", tmp.path())
		.arg("-I")
		.arg(sandbox_path("/opt/aidash/render_office.py"))
		.arg(source)
		.arg(&exported)
		.args([kind, &page.to_string(), &visual.to_string()]);
	let reply: Value = match execute(&mut cmd, 90, 4 << 20).await {
		Err(e) if e.is::<tokio::time::error::Elapsed>() => {
			return Ok(json!({"state":"office_timeout"}));
		}
		result => serde_json::from_slice(&result?.ok_or("office")?)?,
	};
	if reply["state"] != "ready" {
		return Ok(reply);
	}
	let mut image = pdf(
		&exported,
		reply["pdf_page"].as_i64().ok_or("page")?,
		out,
		text,
		10,
	)
	.await?;
	if let Some(count) = reply.get("page_count") {
		image["page_count"] = count.clone();
	}
	Ok(image)
}

fn office_kind(path: &Path) -> Result<Option<&'static str>> {
	let mut archive = zip::ZipArchive::new(File::open(path)?)?;
	let Ok(entry) = archive.by_name("[Content_Types].xml") else {
		return Ok(None);
	};
	let mut xml = String::new();
	const MAX: u64 = 4 << 20;
	if entry.size() > MAX || entry.take(MAX + 1).read_to_string(&mut xml)? as u64 > MAX {
		return Ok(None);
	}
	let doc = roxmltree::Document::parse(&xml)?;
	let mut kinds = doc.root_element().children().filter_map(|node| {
		let mime = node
			.attribute("ContentType")?
			.strip_prefix("application/vnd.openxmlformats-officedocument.")?;
		match (mime, node.attribute("PartName")?) {
			("wordprocessingml.document.main+xml", "/word/document.xml") => Some("docx"),
			("presentationml.presentation.main+xml", "/ppt/presentation.xml") => Some("pptx"),
			("spreadsheetml.sheet.main+xml", "/xl/workbook.xml") => Some("xlsx"),
			_ => None,
		}
	});
	Ok(kinds.next().filter(|_| kinds.next().is_none()))
}

fn resolution(info: &str) -> u32 {
	let side = info.lines().find_map(|line| {
		let fields: Vec<_> = line.split_whitespace().collect();
		if let ["Page", _, "size:", x, "x", y, ..] = fields.as_slice() {
			Some(x.parse::<f64>().ok()?.max(y.parse().ok()?))
		} else {
			None
		}
	});
	side.map_or(150, |s| ((4096. * 72. / s) as u32).clamp(1, 150))
}

async fn pdf(path: &Path, page: i64, out: &Path, text: bool, seconds: u64) -> Result<Value> {
	let info = execute(Command::new("pdfinfo").arg(path), seconds, 1 << 20)
		.await?
		.ok_or("pdfinfo")?;
	let pages = String::from_utf8_lossy(&info)
		.lines()
		.find_map(|s| s.strip_prefix("Pages:")?.trim().parse::<i64>().ok())
		.ok_or("pages")?;
	if !(1..=pages).contains(&page) {
		return Ok(json!({"state":"page_out_of_range","page_count":pages}));
	}
	let page = page.to_string();
	let range = ["-f", &page, "-l", &page];
	if text {
		let raw = execute(
			Command::new("pdftotext")
				.args(range)
				.arg("-layout")
				.arg(path)
				.arg("-"),
			PAGE,
			4097,
		)
		.await?
		.ok_or("text")?;
		let text = raw[..raw.len().min(4096)]
			.utf8_chunks()
			.map(|chunk| chunk.valid())
			.collect::<String>();
		return Ok(
			json!({"state":"text","page_count":pages,"text":text.trim(),"truncated":raw.len()>4096}),
		);
	}
	let size = execute(
		Command::new("pdfinfo").args(range).arg(path),
		seconds,
		1 << 20,
	)
	.await?
	.unwrap_or_default();
	let dpi = resolution(&String::from_utf8_lossy(&size));
	let mut cmd = Command::new("pdftoppm");
	cmd.args(range)
		.args(["-r", &dpi.to_string(), "-png", "-singlefile"])
		.arg(path)
		.arg(out.with_extension(""));
	let result = execute(&mut cmd, PAGE, 0).await;
	if matches!(result, Ok(Some(_))) && out.is_file() {
		return Ok(
			json!({"state":"ready","output":out.file_name().and_then(|s|s.to_str()),"bytes":out.metadata()?.len(),"page_count":pages,"dpi":dpi,"media_type":"image/png"}),
		);
	}
	let _ = fs::remove_file(out);
	match result {
		Err(e) if e.is::<tokio::time::error::Elapsed>() => {
			Ok(json!({"state":"page_timeout","page_count":pages,"seconds":PAGE}))
		}
		Err(e) => Err(e),
		_ => Ok(json!({"state":"malformed","page_count":pages})),
	}
}

#[test]
fn bounds_resolution_and_accepts_missing_page_size() {
	assert_eq!(resolution("Page    1 size: 7200 x 200 pts"), 40);
	assert_eq!(resolution("Page    2 size: 200 x 200 pts"), 150);
	assert_eq!(resolution("Page    3 size: 200 x 999999 pts"), 1);
	assert_eq!(resolution(""), 150);
}
