use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};
const TAIL: usize = 4096;
fn append(tail: &mut Vec<u8>, data: &[u8]) {
	tail.extend_from_slice(data);
	tail.drain(..tail.len().saturating_sub(TAIL));
}
struct Stream {
	name: &'static str,
	source: File,
	save: Option<File>,
	forward: Option<i32>,
	hash: Sha256,
	length: u64,
	eof: bool,
}
pub(super) struct Output {
	streams: Vec<Stream>,
	remaining: u64,
	tail: Vec<u8>,
	pub stderr: Vec<u8>,
	incomplete: bool,
	truncated: bool,
	forward_incomplete: bool,
	background: bool,
}
impl Output {
	pub fn new(req: &Request, child: &mut std::process::Child) -> Result<Self> {
		let background = req.background();
		let mut streams = Vec::new();
		if req.kind == "acp" {
			// Control reports directly to Aidash. No streams, tails or log files.
			return Ok(Self {
				streams,
				remaining: 0,
				tail: vec![],
				stderr: vec![],
				incomplete: false,
				truncated: false,
				forward_incomplete: false,
				background,
			});
		}
		let out: OwnedFd = child.stdout.take().unwrap().into();
		let err: OwnedFd = child.stderr.take().unwrap().into();
		for (name, fd, source) in [("stdout", 1, out), ("stderr", 2, err)] {
			let save = File::options()
				.create_new(true)
				.write(true)
				.mode(0o600)
				.open(path(req.id, name))
				.ok();
			let source = File::from(source);
			check(unsafe { libc::fcntl(source.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) })?;
			streams.push(Stream {
				name,
				source,
				save,
				forward: (!background).then_some(fd),
				hash: Sha256::new(),
				length: 0,
				eof: false,
			});
		}
		Ok(Self {
			incomplete: streams.iter().any(|s| s.save.is_none()),
			streams,
			remaining: req.limit,
			tail: vec![],
			stderr: vec![],
			truncated: false,
			forward_incomplete: false,
			background,
		})
	}
	pub fn close_transport(&mut self) -> Result<()> {
		for s in &mut self.streams {
			s.forward = None
		}
		redirect()
	}
	pub fn finished(&self) -> bool {
		self.streams.iter().all(|s| s.eof)
	}
	pub fn drain(&mut self) -> bool {
		let mut busy = false;
		let mut b = [0; 65536];
		for s in &mut self.streams {
			if s.eof {
				continue;
			}
			let n = match s.source.read(&mut b) {
				Ok(0) => {
					s.eof = true;
					continue;
				}
				Ok(n) => n,
				Err(e)
					if matches!(
						e.kind(),
						io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
					) =>
				{
					continue;
				}
				Err(_) => {
					self.incomplete = true;
					s.eof = true;
					continue;
				}
			};
			busy = true;
			let data = &b[..n];
			if self.background {
				append(&mut self.tail, data);
				if s.name == "stderr" {
					append(&mut self.stderr, data)
				}
			}
			let keep = n.min(self.remaining as usize);
			self.remaining -= keep as u64;
			self.truncated |= keep < n;
			let mut chunk = &data[..keep];
			while let Some(f) = &mut s.save
				&& !chunk.is_empty()
			{
				if let Ok(count) = f.write(chunk)
					&& count > 0
				{
					s.hash.update(&chunk[..count]);
					s.length += count as u64;
					chunk = &chunk[count..];
				} else {
					self.incomplete = true;
					s.save = None
				}
			}
			if let Some(fd) = s.forward {
				for block in data.chunks(4096) {
					let mut p = libc::pollfd {
						fd,
						events: libc::POLLOUT,
						revents: 0,
					};
					if unsafe { libc::poll(&mut p, 1, 0) } != 1
						|| p.revents & libc::POLLOUT == 0
						|| unsafe { libc::write(fd, block.as_ptr().cast(), block.len()) }
							!= block.len() as isize
					{
						self.forward_incomplete = true;
						s.forward = None;
						break;
					}
				}
			}
		}
		busy
	}
	pub fn stamp(&self, v: &mut Value, left: bool) {
		let mut saved = json!({});
		for s in &self.streams {
			saved[s.name] =
				json!({"bytes":s.length,"sha256":format!("{:x}",s.hash.clone().finalize())})
		}
		let unfinished = !left && !self.finished();
		if !unfinished {
			v["saved_output"] = saved
		}
		v["output_incomplete"] = json!(self.incomplete || unfinished);
		v["output_truncated"] = json!(self.truncated);
		if !left {
			v["forward_incomplete"] = json!(self.forward_incomplete || unfinished)
		}
		if self.background {
			v["output_tail"] = json!(STANDARD.encode(&self.tail))
		}
	}
}
