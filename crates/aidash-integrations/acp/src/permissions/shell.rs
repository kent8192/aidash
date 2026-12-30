//! What a shell command says about files, read without running it.
//!
//! This covers what a coding agent writes in the open: quotes, pipelines,
//! redirections, here-documents, substitutions and code passed to a shell or a
//! language like Python. Patterns, programs for `sed` and `awk`, and what `echo`
//! prints count as text. Variables keep their names. Where the end of a construct is
//! in doubt, its text is read as commands too.

use std::{collections::BTreeSet, iter::Peekable, str::Chars};

/// How deep scripts may nest inside scripts before a command counts as unreadable.
const MAX_DEPTH: usize = 16;

/// How many commands may be read, counting one again for every way to read it.
const MAX_COMMANDS: usize = 10_000;

/// Stands in a word for what a command prints there: a variable without a name.
const OUTPUT: &str = "${}";

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Reading {
	/// Every word, or part of one, that may name a file.
	pub(super) paths: Vec<String>,
	/// Those of them the command changes or removes.
	pub(super) writes: Vec<String>,
	/// Those the command takes with everything below them.
	pub(super) trees: Vec<String>,
	/// The directories the command changes to, in order.
	pub(super) directories: Vec<String>,
	/// How many commands were read.
	commands: usize,
}

/// `None` if the command nests too deep or is too long to be read.
pub(super) fn read(command: &str) -> Option<Reading> {
	let mut reading = Reading::default();
	read_script(command, 0, &mut reading)?;
	Some(reading)
}

/// Write `words` as one command line that reads back as the same words.
pub(super) fn quote(words: &[&str]) -> String {
	let quoted: Vec<_> = words
		.iter()
		.map(|word| format!("'{}'", word.replace('\'', r"'\''")))
		.collect();
	quoted.join(" ")
}

fn read_script(text: &str, depth: usize, reading: &mut Reading) -> Option<()> {
	if depth > MAX_DEPTH {
		return None;
	}
	read_parsed(&Lexer::at(text, depth).script(), depth, false, reading)
}

/// `captured` if the output becomes words of another command.
fn read_parsed(script: &Script, depth: usize, captured: bool, reading: &mut Reading) -> Option<()> {
	if script.too_deep {
		return None;
	}
	for nested in &script.substitutions {
		read_parsed(nested, depth + 1, true, reading)?;
	}
	// What the pipeline so far passes on.
	let mut printed = Vec::new();
	for command in &script.commands {
		let mut fed = command.clone();
		fed.fed.extend(printed.iter().cloned());
		read_command(&fed, depth, reading)?;
		let words = &command.words[program_index(&command.words)..];
		if let Some(("echo" | "printf" | "find", arguments)) = words
			.split_first()
			.map(|(program, arguments)| (base_name(program), arguments))
		{
			let output = arguments.join(" ");
			if captured {
				read_names(&output, depth, reading)?;
			}
			printed.push(output);
			// `printf '%s\n'` puts every argument on its own line.
			printed.push(arguments.join("\n"));
		}
		if !command.piped {
			printed.clear();
		}
	}
	Some(())
}

/// Read text that another command takes as the names of files, and return them.
/// `xargs` removes quotes, `read` does not.
fn read_names(text: &str, depth: usize, reading: &mut Reading) -> Option<Vec<String>> {
	let script = Lexer::at(text, depth).script();
	for nested in &script.substitutions {
		read_parsed(nested, depth + 1, true, reading)?;
	}
	let unquoted = script
		.commands
		.into_iter()
		.flat_map(|command| command.words);
	let names: Vec<_> = text
		.split_whitespace()
		.map(str::to_owned)
		.chain(unquoted)
		.collect();
	let files: Vec<_> = names.iter().flat_map(|name| path_parts(name)).collect();
	reading.paths.extend(files.iter().cloned());
	reading.trees.extend(files);
	Some(names)
}

fn read_command(command: &Simple, depth: usize, reading: &mut Reading) -> Option<()> {
	reading.commands += 1;
	if depth > MAX_DEPTH || reading.commands > MAX_COMMANDS {
		return None;
	}
	for file in &command.outputs {
		reading.writes.extend(path_parts(file));
	}
	for file in command.outputs.iter().chain(&command.inputs) {
		reading.paths.extend(path_parts(file));
	}
	let start = program_index(&command.words);
	let (before, rest) = command.words.split_at(start);
	for word in before {
		reading.paths.extend(path_parts(word));
	}
	let Some((program, arguments)) = rest.split_first() else {
		return Some(());
	};
	reading.paths.extend(path_parts(program));
	let program = base_name(program);
	let takes_names = before.iter().any(|word| word == "xargs");
	let mut arguments = arguments.to_vec();
	if takes_names || program == "read" {
		let mut names = BTreeSet::new();
		for text in &command.fed {
			names.extend(read_names(text, depth, reading)?);
		}
		arguments.extend(names);
	}
	let arguments = &arguments[..];
	let operands = || arguments.iter().filter(|word| !word.starts_with('-'));
	match program {
		// Their arguments are text.
		"echo" | "printf" => return Some(()),
		"eval" => return read_script(&arguments.join(" "), depth + 1, reading),
		_ if is_shell(program) => {
			// Options may stand between `-c` and the script, and the script may run
			// the arguments after it.
			let has_script = arguments
				.iter()
				.any(|word| word.starts_with('-') && !word.starts_with("--") && word.contains('c'));
			for word in arguments {
				if has_script {
					read_script(word, depth + 1, reading)?;
				} else {
					reading.paths.extend(path_parts(word));
				}
			}
			for text in &command.fed {
				read_script(text, depth + 1, reading)?;
			}
			return Some(());
		}
		_ if is_language(program) => {
			let texts = arguments.iter().chain(&command.fed);
			reading
				.paths
				.extend(texts.flat_map(|text| paths_in_code(text)));
			reading
				.paths
				.extend(arguments.iter().flat_map(|word| path_parts(word)));
		}
		"find" => reading
			.paths
			.extend(arguments.iter().flat_map(|word| path_parts(word))),
		"grep" | "egrep" | "fgrep" | "rg" | "sed" | "awk" | "gawk" => {
			let files = files_beside_pattern(program, arguments)
				.unwrap_or_else(|| arguments.iter().map(String::as_str).collect());
			let files: Vec<_> = files.into_iter().flat_map(path_parts).collect();
			if program == "sed" && arguments.iter().any(|word| edits_in_place(word)) {
				reading.writes.extend(files.iter().cloned());
			}
			let recursive = |word: &String| {
				word.starts_with("--recursive")
					|| (word.starts_with('-')
						&& !word.starts_with("--")
						&& word.contains(['r', 'R']))
			};
			if program == "rg" || (program.ends_with("grep") && arguments.iter().any(recursive)) {
				reading.trees.extend(files.iter().cloned());
				if files.is_empty() {
					reading.trees.push(".".to_owned());
				}
			}
			reading.paths.extend(files);
		}
		_ => {
			reading
				.paths
				.extend(arguments.iter().flat_map(|word| path_parts(word)));
			// `find . -exec sh -c '...'`, `uv run python -c '...'`
			let runs_code = |word: &String| {
				let program = base_name(word);
				is_shell(program) || is_language(program)
			};
			if let Some(at) = arguments.iter().position(runs_code) {
				let nested = Simple {
					words: arguments[at..].to_vec(),
					fed: command.fed.clone(),
					..Simple::default()
				};
				read_command(&nested, depth, reading)?;
			}
		}
	}
	match program {
		"cd" | "pushd" if !arguments.iter().any(|word| word == "-") => {
			let directory = operands().next().cloned();
			reading
				.directories
				.push(directory.unwrap_or_else(|| "~".to_owned()));
		}
		"find" => read_found(arguments, depth, reading)?,
		"tar" | "zip" | "diff" => reading
			.trees
			.extend(arguments.iter().flat_map(|word| path_parts(word))),
		"rm" | "rmdir" | "unlink" | "mv" | "chmod" | "chown" | "touch" | "mkdir" | "tee"
		| "truncate" => {
			let files: Vec<_> = operands().flat_map(|word| path_parts(word)).collect();
			reading.trees.extend(files.iter().cloned());
			reading.writes.extend(files);
		}
		"dd" => {
			let output = arguments.iter().filter_map(|word| word.strip_prefix("of="));
			reading.writes.extend(output.map(str::to_owned));
		}
		"cp" | "ln" | "install" | "rsync" => {
			let files: Vec<_> = arguments.iter().flat_map(|word| path_parts(word)).collect();
			reading.trees.extend(files.iter().cloned());
			// Only the destination changes. It is the last operand, or `-t` or
			// `xargs` puts it elsewhere.
			let names_target =
				|word: &String| word.starts_with("-t") || word.starts_with("--target");
			if takes_names || (program != "rsync" && arguments.iter().any(names_target)) {
				reading.writes.extend(files);
			} else {
				let destination = operands().next_back().into_iter();
				reading
					.writes
					.extend(destination.flat_map(|word| path_parts(word)));
			}
		}
		"perl" | "yq" if arguments.iter().any(|word| edits_in_place(word)) => {
			reading
				.writes
				.extend(operands().flat_map(|word| path_parts(word)));
		}
		_ => {}
	}
	Some(())
}

/// Read what `find` does with the files it finds.
fn read_found(arguments: &[String], depth: usize, reading: &mut Reading) -> Option<()> {
	let is_root = |word: &&String| !word.starts_with(['-', '(', '!']);
	let roots: Vec<_> = arguments.iter().take_while(is_root).cloned().collect();
	let files = || roots.iter().flat_map(|root| path_parts(root));
	let mut words = arguments.iter();
	while let Some(word) = words.next() {
		if word == "-delete" {
			reading.writes.extend(files());
		} else if word.starts_with("-exec") || word.starts_with("-ok") {
			let command = Simple {
				words: words
					.by_ref()
					.take_while(|word| !matches!(word.as_str(), ";" | "+"))
					.flat_map(|word| match word.as_str() {
						"{}" => roots.clone(),
						_ => vec![word.clone()],
					})
					.collect(),
				..Simple::default()
			};
			read_command(&command, depth + 1, reading)?;
		} else {
			continue;
		}
		reading.trees.extend(files());
	}
	Some(())
}

fn base_name(program: &str) -> &str {
	program.rsplit('/').next().unwrap_or_default()
}

fn is_shell(program: &str) -> bool {
	matches!(program, "sh" | "bash" | "dash" | "zsh" | "ksh")
}

fn is_language(program: &str) -> bool {
	matches!(
		program,
		"python" | "python3" | "node" | "ruby" | "perl" | "php" | "deno" | "bun"
	)
}

/// Where the program's own name stands, after assignments, shell keywords and
/// the programs that run another one.
fn program_index(words: &[String]) -> usize {
	let mut wrapped = false;
	words
		.iter()
		.take_while(|word| {
			let word = word.as_str();
			let assigns = word.split_once('=').is_some_and(|(name, _)| {
				!name.is_empty()
					&& name
						.bytes()
						.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
			});
			let wrapper = matches!(
				word,
				"env" | "sudo" | "nohup" | "exec" | "command" | "xargs" | "timeout" | "nice"
			);
			let keyword = matches!(
				word,
				"{" | "}"
					| "!" | "if" | "then"
					| "elif" | "else"
					| "while" | "until"
					| "do" | "time"
			);
			// `timeout 10s`, `xargs -I {}`
			let option = wrapped
				&& (word.starts_with(['-', '{']) || word.starts_with(|c: char| c.is_ascii_digit()));
			wrapped |= wrapper;
			assigns || wrapper || keyword || option
		})
		.count()
}

/// `-i`, `-pi`, `-Ei`, `-i.bak` or `--in-place`.
fn edits_in_place(word: &str) -> bool {
	let short = word.strip_prefix('-').unwrap_or_default();
	word.starts_with("--in-place")
		|| short
			.bytes()
			.take_while(|byte| byte.is_ascii_lowercase() || *byte == b'E')
			.any(|flag| flag == b'i')
}

/// The words of a search or an edit that may name files. That is every word but the
/// pattern or program, which an option gives or else is the first operand. `None` if an
/// option is unknown here, because it may change what the others mean.
fn files_beside_pattern<'a>(program: &str, arguments: &'a [String]) -> Option<Vec<&'a str>> {
	let is_awk = matches!(program, "awk" | "gawk");
	// The options without a value, and those with one.
	let (flags, valued) = match program {
		"rg" => ("0.FHILNPSUVabchilnopqsuvwxz", "ABCEMTdgjmrt"),
		"sed" => ("Ebnrsuz", "l"),
		_ if is_awk => ("", "Fv"),
		_ => ("EFGHILPRTUVZabchilnoqrsuvwxyz", "ABCDdm"),
	};
	let mut words = arguments.iter().map(String::as_str);
	let (mut files, mut operands) = (Vec::new(), Vec::new());
	let mut has_pattern = false;
	while let Some(word) = words.next() {
		if word == "--" {
			operands.extend(words);
			break;
		}
		if let Some(option) = word.strip_prefix("--") {
			let name = option.split('=').next().unwrap_or_default();
			let known = matches!(
				name,
				"after-context"
					| "before-context"
					| "color" | "context"
					| "count" | "exclude"
					| "exclude-dir" | "extended-regexp"
					| "files-with-matches"
					| "fixed-strings"
					| "glob" | "hidden"
					| "ignore-case" | "in-place"
					| "include" | "line-number"
					| "max-count" | "no-heading"
					| "no-ignore" | "only-matching"
					| "perl-regexp" | "quiet"
					| "recursive" | "type"
					| "word-regexp"
			);
			if is_awk || !known {
				return None;
			}
			files.push(word);
			continue;
		}
		let Some(letters) = word.strip_prefix('-').filter(|rest| !rest.is_empty()) else {
			operands.push(word);
			continue;
		};
		for (at, letter) in letters.char_indices() {
			if flags.contains(letter) {
				continue;
			}
			let attached = &letters[at + letter.len_utf8()..];
			let value = if !attached.is_empty() || (program == "sed" && letter == 'i') {
				Some(attached)
			} else {
				words.next()
			};
			match letter {
				'e' => has_pattern = true,
				'f' => {
					has_pattern = true;
					files.extend(value);
				}
				// Where to keep the former version.
				'i' if program == "sed" => files.extend(value),
				_ if valued.contains(letter) => files.extend(value),
				_ => return None,
			}
			break;
		}
	}
	files.extend(operands.into_iter().skip(usize::from(!has_pattern)));
	Some(files)
}

/// The parts of a word that may name a file: `--file=/a`, `host:/b`, `-C/c`,
/// `${NAME-/d}`.
fn path_parts(word: &str) -> impl Iterator<Item = String> + '_ {
	let defaults = word.match_indices("${").filter_map(|(at, start)| {
		let expansion = &word[at + start.len()..];
		let operator = expansion.find(['-', '+', '?', '}'])?;
		Some(&expansion[operator + 1..]).filter(|_| !expansion[operator..].starts_with('}'))
	});
	let parts = word.split(['=', ':', ',', '@']).filter_map(|part| {
		if part.starts_with('-') {
			Some(&part[part.find(['/', '~', '$'])?..])
		} else {
			// `{/a,/b}`
			let first = part.trim_start_matches('{');
			let is_path = first.starts_with(['/', '~', '$', '.']);
			Some(if is_path { first } else { part })
		}
	});
	parts
		.chain(defaults)
		.filter(|part| !part.is_empty())
		.map(str::to_owned)
}

/// A variable or `~` at the start of a word.
pub(super) struct Variable<'a> {
	pub(super) name: &'a str,
	/// Whether it stands for the plain value, as `${NAME%x}` does not.
	pub(super) plain: bool,
	pub(super) rest: &'a str,
}

pub(super) fn leading_variable(word: &str) -> Option<Variable<'_>> {
	if word.starts_with('~') {
		let (user, rest) = word.split_at(word.find('/').unwrap_or(word.len()));
		let name = if user == "~+" { "PWD" } else { "HOME" };
		return Some(Variable {
			name,
			plain: true,
			rest,
		});
	}
	let in_name = |ch: char| ch.is_ascii_alphanumeric() || ch == '_';
	let text = word.strip_prefix('$')?;
	if let Some(text) = text.strip_prefix('{') {
		let (name, tail) = text.split_at(text.find(|ch| !in_name(ch)).unwrap_or(text.len()));
		return Some(Variable {
			name,
			plain: tail.starts_with('}'),
			rest: tail.split_once('}').map_or("", |(_, rest)| rest),
		});
	}
	let length = match text.chars().next()? {
		ch if ch.is_ascii_digit() || "@*#?$!-".contains(ch) => 1,
		ch if in_name(ch) => text.find(|ch| !in_name(ch)).unwrap_or(text.len()),
		_ => return None,
	};
	let (name, rest) = text.split_at(length);
	Some(Variable {
		name,
		plain: true,
		rest,
	})
}

/// The absolute and home-relative paths a program text spells out.
fn paths_in_code(text: &str) -> impl Iterator<Item = String> + '_ {
	text.split(|ch: char| ch.is_whitespace() || "'\"`()[]<>;,:=|&!?*^\\".contains(ch))
		// `/{id}` is a placeholder here and no wildcard.
		.filter_map(|part| part.split("/{").next())
		.filter(|part| part.starts_with(['/', '~', '$']) || part.starts_with(".."))
		.map(str::to_owned)
}

/// One simple command.
#[derive(Clone, Default)]
struct Simple {
	words: Vec<String>,
	/// Files it redirects output to.
	outputs: Vec<String>,
	/// Files it redirects input from.
	inputs: Vec<String>,
	/// Text the script itself gives it as input.
	fed: Vec<String>,
	/// Whether its output goes to the next command.
	piped: bool,
}

#[derive(Default)]
struct Script {
	commands: Vec<Simple>,
	/// The commands inside `$(...)`, `<(...)` and backquotes.
	substitutions: Vec<Script>,
	/// Whether something in it was nested too deep to be read.
	too_deep: bool,
}

/// A here-document whose text starts on the next line.
struct Document {
	end: String,
	indented: bool,
	/// A quoted `end` keeps the shell from expanding the text.
	quoted: bool,
}

/// What the word being read is for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
	Argument,
	Output,
	Input,
	HereString,
	HereDocument { indented: bool },
}

struct Lexer<'a> {
	text: Peekable<Chars<'a>>,
	script: Script,
	command: Simple,
	/// `None` between words, so that `''` still counts as one.
	word: Option<String>,
	/// Whether a part of the word was quoted.
	quoted: bool,
	role: Role,
	awaited: Vec<Document>,
	/// The first command of the current line.
	line: usize,
	/// How many `case` are open. Their patterns end with a parenthesis.
	cases: usize,
	depth: usize,
}

impl<'a> Lexer<'a> {
	fn at(text: &'a str, depth: usize) -> Self {
		Self::from(text.chars().peekable(), depth)
	}

	fn from(text: Peekable<Chars<'a>>, depth: usize) -> Self {
		Self {
			text,
			script: Script::default(),
			command: Simple::default(),
			word: None,
			quoted: false,
			role: Role::Argument,
			awaited: Vec::new(),
			line: 0,
			cases: 0,
			depth,
		}
	}

	fn script(mut self) -> Script {
		self.run(false);
		self.script
	}

	/// Read to the end, or to the parenthesis that closes a substitution.
	fn run(&mut self, in_substitution: bool) {
		let mut open = 0;
		while let Some(ch) = self.text.next() {
			match ch {
				'\'' => {
					self.quoted = true;
					let quoted = self.through('\'');
					self.push(&quoted);
				}
				'"' => {
					self.quoted = true;
					self.push("");
					self.expanded(Some('"'));
				}
				'\\' => match self.text.next() {
					Some('\n') | None => {}
					Some(escaped) => {
						self.quoted = true;
						self.push(escaped.encode_utf8(&mut [0; 4]));
					}
				},
				'$' if self.text.next_if_eq(&'(').is_some() => self.substitution(),
				'$' if self.text.next_if_eq(&'\'').is_some() => self.escaped(),
				// `$"..."` is a quote too.
				'$' if self.text.peek() == Some(&'"') => {}
				'`' => self.backquoted(),
				'(' if in_substitution => {
					open += 1;
					self.end_command();
				}
				')' if in_substitution => {
					// A here-document can't start in the text after it.
					self.end_command();
					if open > 0 {
						open -= 1;
					} else if self.cases == 0 {
						return;
					}
				}
				'#' if self.word.is_none() => {
					while self.text.next_if(|ch| *ch != '\n').is_some() {}
				}
				'\n' => self.end_line(),
				'>' => self.redirect_output(),
				'<' => self.redirect_input(),
				'&' if self.text.next_if_eq(&'>').is_some() => self.redirect_output(),
				'|' => {
					self.end_word();
					self.command.piped = self.text.next_if_eq(&'|').is_none();
					self.text.next_if_eq(&'&');
					self.end_command();
				}
				';' | '&' | '(' | ')' => self.end_command(),
				_ if ch.is_whitespace() => self.end_word(),
				_ => self.push(ch.encode_utf8(&mut [0; 4])),
			}
		}
		self.end_line();
	}

	fn push(&mut self, text: &str) {
		self.word.get_or_insert_default().push_str(text);
	}

	/// The text up to the next `end`, which is consumed.
	fn through(&mut self, end: char) -> String {
		let mut text = String::new();
		while let Some(ch) = self.text.next().filter(|ch| *ch != end) {
			text.push(ch);
		}
		text
	}

	/// Text in which the shell expands variables and commands, up to `end`.
	fn expanded(&mut self, end: Option<char>) {
		while let Some(ch) = self.text.next().filter(|ch| Some(*ch) != end) {
			match ch {
				'\\' => match self.text.next() {
					Some('\n') | None => {}
					Some(escaped) => self.push(escaped.encode_utf8(&mut [0; 4])),
				},
				'$' if self.text.next_if_eq(&'(').is_some() => self.substitution(),
				'`' => self.backquoted(),
				_ => self.push(ch.encode_utf8(&mut [0; 4])),
			}
		}
	}

	/// Read `$'...'` after its opening quote.
	fn escaped(&mut self) {
		self.quoted = true;
		self.push("");
		while let Some(ch) = self.text.next().filter(|ch| *ch != '\'') {
			let ch = match ch {
				'\\' => match self.text.next() {
					Some('n') => '\n',
					Some('t') => '\t',
					Some('r') => '\r',
					Some('x') => self.code(16, 2, 0),
					Some('u') => self.code(16, 4, 0),
					Some('U') => self.code(16, 8, 0),
					Some(first) if first.is_digit(8) => {
						self.code(8, 2, first.to_digit(8).unwrap_or_default())
					}
					Some(escaped) => escaped,
					None => return,
				},
				_ => ch,
			};
			self.push(ch.encode_utf8(&mut [0; 4]));
		}
	}

	/// The character whose code goes on for at most `digits` digits.
	fn code(&mut self, radix: u32, digits: usize, first: u32) -> char {
		let mut code = first;
		for _ in 0..digits {
			let Some(digit) = self.text.next_if(|ch| ch.is_digit(radix)) else {
				break;
			};
			code = code.wrapping_mul(radix) + digit.to_digit(radix).unwrap_or_default();
		}
		char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER)
	}

	/// Read `$(...)` after its opening parenthesis.
	fn substitution(&mut self) {
		self.push(OUTPUT);
		if self.depth >= MAX_DEPTH {
			self.script.too_deep = true;
			return;
		}
		let mut nested = Lexer::from(self.text.clone(), self.depth + 1);
		nested.run(true);
		self.text = nested.text;
		self.script.substitutions.push(nested.script);
	}

	/// Read a command after its opening backquote.
	fn backquoted(&mut self) {
		self.push(OUTPUT);
		let mut text = String::new();
		while let Some(ch) = self.text.next().filter(|ch| *ch != '`') {
			let escaped = (ch == '\\')
				.then(|| self.text.next_if(|ch| matches!(ch, '`' | '\\' | '$')))
				.flatten();
			text.push(escaped.unwrap_or(ch));
		}
		self.substituted(&text);
	}

	fn substituted(&mut self, text: &str) {
		if self.depth >= MAX_DEPTH {
			self.script.too_deep = true;
		} else {
			let nested = self.nested(text).script();
			self.script.substitutions.push(nested);
		}
	}

	fn nested<'b>(&self, text: &'b str) -> Lexer<'b> {
		Lexer::at(text, self.depth + 1)
	}

	/// End the word before a redirection. A number there is a file descriptor.
	fn before_redirect(&mut self) {
		let descriptor = |word: &String| word.bytes().all(|byte| byte.is_ascii_digit());
		if self.word.as_ref().is_some_and(descriptor) {
			self.word = None;
		}
		self.end_word();
	}

	fn redirect_output(&mut self) {
		self.before_redirect();
		while self
			.text
			.next_if(|ch| matches!(ch, '>' | '|' | '&'))
			.is_some()
		{}
		self.role = Role::Output;
		if self.text.next_if_eq(&'(').is_some() {
			self.substitution();
		}
	}

	fn redirect_input(&mut self) {
		self.before_redirect();
		self.role = Role::Input;
		if self.text.next_if_eq(&'(').is_some() {
			self.substitution();
		} else if self.text.next_if_eq(&'<').is_some() {
			self.role = if self.text.next_if_eq(&'<').is_some() {
				Role::HereString
			} else {
				let indented = self.text.next_if_eq(&'-').is_some();
				Role::HereDocument { indented }
			};
		}
	}

	fn end_word(&mut self) {
		let quoted = std::mem::take(&mut self.quoted);
		let Some(word) = self.word.take() else {
			return;
		};
		match std::mem::replace(&mut self.role, Role::Argument) {
			Role::Argument => {
				let words = &mut self.command.words;
				if matches!(word.as_str(), "case" | "esac") && program_index(words) == words.len() {
					self.cases = match word.as_str() {
						"case" => self.cases + 1,
						_ => self.cases.saturating_sub(1),
					};
				}
				words.push(word);
			}
			Role::Output => self.command.outputs.push(word),
			Role::Input => self.command.inputs.push(word),
			Role::HereString => self.command.fed.push(word),
			Role::HereDocument { indented } => self.awaited.push(Document {
				end: word,
				indented,
				quoted,
			}),
		}
	}

	fn end_command(&mut self) {
		self.end_word();
		self.role = Role::Argument;
		self.script.commands.push(std::mem::take(&mut self.command));
	}

	/// End the line, and read the here-documents it announced. Their text may be
	/// piped on, so every command of the line counts as fed with it.
	fn end_line(&mut self) {
		self.end_command();
		for Document {
			end,
			indented,
			quoted,
		} in std::mem::take(&mut self.awaited)
		{
			let mut document = String::new();
			let mut ended = false;
			while self.text.peek().is_some() {
				let line = self.through('\n');
				let content = if indented {
					line.trim_start_matches('\t')
				} else {
					&line
				};
				if content == end {
					ended = true;
					break;
				}
				document.push_str(&line);
				document.push('\n');
			}
			if !ended {
				// It may have been no here-document, as in `((1 << 2))`.
				self.substituted(&document);
			} else if !quoted {
				let mut text = self.nested(&document);
				text.expanded(None);
				let Script {
					substitutions,
					too_deep,
					..
				} = text.script;
				self.script.substitutions.extend(substitutions);
				self.script.too_deep |= too_deep;
			}
			for command in &mut self.script.commands[self.line..] {
				command.fed.push(document.clone());
			}
		}
		self.line = self.script.commands.len();
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn reading(command: &str) -> Reading {
		read(command).unwrap()
	}

	#[test]
	fn words_keep_their_quotes_together_and_split_where_a_path_may_start() {
		let read = reading(r#"tool --file=/a/b host:/c -C/d "x y" 'it''s' e\ f"#);
		assert_eq!(
			read.paths,
			["tool", "/a/b", "host", "/c", "/d", "x y", "its", "e f"]
		);
		assert!(read.writes.is_empty() && read.directories.is_empty());
	}

	#[test]
	fn redirections_and_file_commands_name_what_they_change() {
		for (command, writes) in [
			("make 2>err.log >>out.log", &["err.log", "out.log"][..]),
			("run &>all.log", &["all.log"]),
			("sort < in.txt > out.txt", &["out.txt"]),
			("cp a.txt b.txt dest/", &["dest/"]),
			("mv a b", &["a", "b"]),
			("date | tee -a log.txt", &["log.txt"]),
			(
				"find . -name x | xargs -I {} rm -f {} old",
				&["{}", "old", ".", "x"],
			),
			("dd if=in of=out", &["out"]),
			("sed -i /a/d f", &["f"]),
			("sed -Ei.bak -e /a/d f", &[".bak", "f"]),
			("perl -pi -e s/a/b/ f", &["s/a/b/", "f"]),
			("perl -Mstrict f", &[]),
			("if true; then touch f; fi", &["f"]),
			("cat a.txt", &[]),
		] {
			assert_eq!(reading(command).writes, writes, "{command}");
		}
	}

	#[test]
	fn a_nested_script_is_read_like_the_outer_one() {
		for command in [
			"bash -lc 'cat /a/b'",
			"sh <<'EOF'\ncat /a/b\nEOF",
			"x=$(cat /a/b)",
			"echo \"$(cat /a/b)\"",
			"echo `cat /a/b`",
			"diff <(cat /a/b) c",
			"eval 'cat /a/b'",
			"python3 -c 'open(\"/a/b\")'",
			"cat <<EOF | python3 -\nopen('/a/b')\nEOF",
		] {
			assert!(
				reading(command).paths.contains(&"/a/b".to_owned()),
				"{command}"
			);
		}
	}

	#[test]
	fn text_is_not_taken_for_a_path() {
		for command in [
			"echo 'see /a/b'",
			"printf /a/b",
			"grep -rn -A 3 /a/b src",
			"rg -t rust '\"/a/b\"' src",
			"sed 's|/a/b|x|' notes.md",
			"cat > notes.md <<'EOF'\nopen /a/b\nEOF",
			"true # cat /a/b",
		] {
			assert!(
				!reading(command).paths.iter().any(|path| path == "/a/b"),
				"{command}"
			);
		}
	}

	#[test]
	fn quoted_words_read_back_as_they_were() {
		let words = ["bash", "-c", "cat 'it'\\''s' /a/b"];
		assert_eq!(
			Lexer::at(&quote(&words), 0).script().commands[0].words,
			words
		);
	}

	#[test]
	fn a_command_nested_beyond_reason_is_not_read() {
		let deep = |levels: usize| format!("{}ls{}", "$(".repeat(levels), ")".repeat(levels));
		assert!(read(&deep(MAX_DEPTH)).is_some());
		assert_eq!(read(&deep(100_000)), None);
		// Each level here is read in more than one way.
		let commands = "find . -exec find . -exec env -C . bash -c ".repeat(5_000);
		assert_eq!(read(&commands), None);
		assert_eq!(read(&"ls\n".repeat(MAX_COMMANDS + 1)), None);
	}
}
