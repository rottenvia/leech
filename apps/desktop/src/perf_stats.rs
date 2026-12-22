//! Performance statistics, kept in `logs/performance.jsonl`: startup time, frame times and
//! memory use, with the version, system and graphics card they came from, and the connection
//! journal (`client_core::journal`: requests, disconnects, close codes, why a session ended).
//! The lines are also sent to Leech's own receiver (`tools/stats-worker`), which only its
//! developer can read, once the notice about them has been answered. Stream and call quality
//! stay in `stream.log`. Nothing names a person, server, channel or message, and the file is bounded
//! like the stream log.
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

/// Each file is cut at this size and kept once as `performance.previous.jsonl`.
const MAX_BYTES: u64 = 512 * 1024;
const FILE: &str = "performance.jsonl";
const PREVIOUS: &str = "performance.previous.jsonl";
/// Where the lines go. Nothing is sent, and no notice is due, while it is empty.
const RECEIVER: &str = "https://leech-stats.leech-stats.workers.dev/v1/performance";
/// How far into `FILE` the lines were sent, then that file's first line.
const SENT: &str = "performance.sent";
/// A random name for this installation, so its lines can be told apart from others'.
const INSTALL: &str = "performance.id";
/// Holds `NOTICE_VERSION` once the notice asking whether statistics may be kept and sent was
/// answered. An older notice said less, so it asks again when what is sent grows.
const NOTICE: &str = "performance.notice";
const NOTICE_VERSION: &str = "3";
/// Journal entries per line, so one line stays far below the receiver's request limit.
const LOG_LINE: usize = 200;
/// Lines go at launch and then at most this often; each request carries at most `BATCH`.
const SEND_INTERVAL: Duration = Duration::from_secs(60 * 60);
const BATCH: usize = 128 * 1024;
/// One summary line per interval of use, and one when Leech closes.
const INTERVAL: Duration = Duration::from_secs(5 * 60);
const MEMORY_INTERVAL: Duration = Duration::from_secs(30);
/// Upper bounds of the frame-time buckets, in microseconds; the last bucket is open.
const LIMITS: [u64; 6] = [4_000, 8_000, 16_000, 33_000, 66_000, 132_000];
/// A frame this long is felt as a freeze and noted, at most once per `STALL_EVERY`.
const STALL: Duration = Duration::from_millis(250);
const STALL_EVERY: Duration = Duration::from_secs(30);
/// Whether statistics are on, for a panic on any thread.
static KEPT: AtomicBool = AtomicBool::new(false);

/// Notes every panic and writes the journal at once, as the process may not live to the next
/// write.
pub fn watch_panics(directory: Option<PathBuf>, enabled: bool) {
	KEPT.store(enabled, Ordering::Release);
	let previous = std::panic::take_hook();
	std::panic::set_hook(Box::new(move |info| {
		let payload = info.payload();
		let message = payload.downcast_ref::<&'static str>().map_or_else(
			|| {
				payload
					.downcast_ref::<String>()
					.map_or("not text", |text| known_panic(text))
			},
			|text| *text,
		);
		client_core::journal::note(
			"panic",
			format!(
				"{} on the {} thread: {message}",
				info.location().map_or_else(
					|| "unknown place".to_owned(),
					|at| format!("{}:{}", short_path(at.file()), at.line())
				),
				std::thread::current().name().unwrap_or("unnamed"),
			),
		);
		if let Some(directory) = directory.as_ref().filter(|_| KEPT.load(Ordering::Acquire)) {
			let text: String = journal_lines(unix_seconds(), &client_core::journal::take())
				.map(|line| format!("{line}\n"))
				.collect();
			append(directory, &text);
		}
		previous(info);
	}));
}

/// A formatted panic may quote what it failed on, a message for one. Only what the standard
/// library says with nothing but numbers in it is kept whole.
fn known_panic(text: &str) -> &str {
	const FAILED: &str = "called `Result::unwrap()` on an `Err` value";
	if text.starts_with(FAILED) {
		FAILED
	} else if [
		"index out of bounds: ",
		"range ",
		"slice index ",
		"copy_from_slice: ",
	]
	.iter()
	.any(|start| text.starts_with(start))
		&& !text.contains(['`', '\'', '"'])
	{
		text
	} else {
		"message left out"
	}
}

/// The end of a source path: its start may name whoever built it.
fn short_path(path: &str) -> &str {
	path.rmatch_indices(['/', '\\'])
		.nth(3)
		.map_or(path, |(at, _)| &path[at + 1..])
}

fn journal_lines(
	at: u64,
	entries: &[client_core::journal::Entry],
) -> impl Iterator<Item = serde_json::Value> {
	entries.chunks(LOG_LINE).map(move |entries| {
		serde_json::json!({
			"at": at,
			"version": env!("CARGO_PKG_VERSION"),
			"log": entries,
		})
	})
}

#[derive(Default)]
pub struct Stats {
	directory: Option<PathBuf>,
	/// Whether this session's header line has been written.
	introduced: bool,
	started: Option<Instant>,
	buckets: [u64; LIMITS.len() + 1],
	max_micros: u64,
	memory: u64,
	memory_peak: u64,
	next_memory: Option<Instant>,
	next_write: Option<Instant>,
	startup_ms: Option<u32>,
	session_frames: u64,
	session_slow: u64,
	/// When the last frozen frame was noted, and how many went unnoted since.
	stalled: Option<Instant>,
	stalls: u32,
	next_send: Option<Instant>,
	sending: Arc<AtomicBool>,
	notice_recorded: bool,
	/// The lines kept earlier were deleted when statistics were turned off.
	forgotten: bool,
}

impl Stats {
	pub fn new(directory: Option<PathBuf>) -> Self {
		Self {
			directory,
			..Self::default()
		}
	}

	/// Whether this launch owes the one-time notice that statistics are kept and sent.
	pub fn notice_due(&self) -> bool {
		!RECEIVER.is_empty()
			&& self.directory.as_ref().is_some_and(|directory| {
				std::fs::read_to_string(directory.join(NOTICE))
					.ok()
					.as_deref() != Some(NOTICE_VERSION)
			})
	}

	/// This installation's random name, which tells its lines apart in the receiver.
	pub fn install_id(&self) -> Option<String> {
		install(self.directory.as_ref()?)
	}

	/// Sends what is kept within seconds instead of at the next hourly send, after something
	/// worth seeing at once, such as a session that ended.
	pub fn send_soon(&mut self) {
		let soon = Instant::now() + Duration::from_secs(2);
		self.next_send = Some(self.next_send.map_or(soon, |next| next.min(soon)));
	}

	/// Records that the notice was answered, so no launch shows it again.
	pub fn notice_answered(&mut self) {
		if std::mem::replace(&mut self.notice_recorded, true) {
			return;
		}
		if let Some(directory) = &self.directory {
			let _ = std::fs::create_dir_all(directory);
			let _ = std::fs::write(directory.join(NOTICE), NOTICE_VERSION);
		}
	}

	/// Sends the lines not sent yet in the background, at launch, soon after a finished
	/// stream is written and otherwise hourly, while `allowed`. A failed send is retried at
	/// the next one.
	pub fn send(&mut self, runtime: &tokio::runtime::Runtime, allowed: bool) {
		let Some(directory) = self
			.directory
			.clone()
			.filter(|_| allowed && !RECEIVER.is_empty())
		else {
			return;
		};
		let now = Instant::now();
		if self.next_send.is_some_and(|next| now < next)
			|| self.sending.swap(true, Ordering::AcqRel)
		{
			return;
		}
		self.next_send = Some(now + SEND_INTERVAL);
		let sending = self.sending.clone();
		runtime.spawn(async move {
			let _ = send_unsent(&directory).await;
			sending.store(false, Ordering::Release);
		});
	}

	pub fn begin(&mut self) {
		self.started = Some(Instant::now());
	}

	/// Ends the frame begun last and, while statistics are on, counts it and writes a
	/// summary once an interval has passed. The session summary, when memory was sampled.
	/// `screen` is a fixed name of what Leech showed.
	pub fn finish(
		&mut self,
		enabled: bool,
		screen: &'static str,
		gpu: &str,
		refresh: Option<Duration>,
	) -> Option<String> {
		let started = self.started.take()?;
		KEPT.store(enabled, Ordering::Release);
		if !enabled {
			// Streams summed up and the journal kept while statistics are off are dropped too.
			discord_voice::stream_log::take_summaries();
			client_core::journal::take();
			// So are the lines not sent yet, or turning statistics on again would send them.
			if let Some(directory) = self.directory.as_ref().filter(|_| !self.forgotten) {
				for file in [FILE, PREVIOUS, SENT] {
					let _ = std::fs::remove_file(directory.join(file));
				}
			}
			*self = Self {
				next_send: self.next_send,
				sending: self.sending.clone(),
				notice_recorded: self.notice_recorded,
				forgotten: true,
				..Self::new(self.directory.take())
			};
			return None;
		}
		self.forgotten = false;
		let micros = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
		self.buckets[LIMITS.partition_point(|limit| *limit < micros)] += 1;
		self.max_micros = self.max_micros.max(micros);
		self.session_frames += 1;
		self.session_slow += u64::from(micros > 16_000);
		let now = Instant::now();
		if let Some(stall) = self.stall(now - started, screen, now) {
			client_core::journal::note("ui", stall);
		}
		let next = *self.next_write.get_or_insert(now + INTERVAL);
		if now >= next {
			self.next_write = Some(now + INTERVAL);
			self.write(gpu, refresh, false);
		}
		if self.next_memory.is_some_and(|next| now < next) {
			return None;
		}
		self.next_memory = Some(now + MEMORY_INTERVAL);
		if let Some(bytes) = platform::memory::private_working_set() {
			self.memory = bytes;
			self.memory_peak = self.memory_peak.max(bytes);
		}
		Some(self.summary())
	}

	fn stall(&mut self, took: Duration, screen: &str, now: Instant) -> Option<String> {
		if took < STALL {
			return None;
		}
		if self.stalled.is_some_and(|last| now - last < STALL_EVERY) {
			self.stalls += 1;
			return None;
		}
		self.stalled = Some(now);
		let more = match std::mem::take(&mut self.stalls) {
			0 => String::new(),
			more => format!("; {more} more since the last one noted"),
		};
		Some(format!("froze {} ms on {screen}{more}", took.as_millis()))
	}

	/// The launch-to-ready time of this session.
	pub fn startup(&mut self, ms: u32) {
		self.startup_ms.get_or_insert(ms);
	}

	/// Writes what this interval holds; on close, `wait` for the file before exiting.
	/// Streams finished since the last write go with it, even when Leech drew no frame, as
	/// while it stayed minimized over a game.
	pub fn write(&mut self, gpu: &str, refresh: Option<Duration>, wait: bool) {
		let frames: u64 = self.buckets.iter().sum();
		let streams = discord_voice::stream_log::take_summaries();
		let journal = client_core::journal::take();
		let Some(directory) = self
			.directory
			.clone()
			.filter(|_| frames > 0 || !streams.is_empty() || !journal.is_empty())
		else {
			return;
		};
		let header = (!self.introduced).then(|| {
			serde_json::json!({
				"session": unix_seconds(),
				"version": env!("CARGO_PKG_VERSION"),
				"system": discord_voice::stream_log::system(),
				"arch": std::env::consts::ARCH,
				"gpu": gpu,
				"refresh_hz": refresh.map(|period| (1.0 / period.as_secs_f64()).round()),
			})
		});
		self.introduced = true;
		let at = unix_seconds();
		let line = (frames > 0).then(|| {
			serde_json::json!({
				"at": at,
				"startup_ms": self.startup_ms.take(),
				"frame_us_limits": LIMITS,
				"frame_us_buckets": self.buckets,
				"frame_us_max": self.max_micros,
				"memory_mb": self.memory >> 20,
				"memory_peak_mb": self.memory_peak >> 20,
			})
		});
		let streams: Vec<_> = streams
			.into_iter()
			.map(|stream| serde_json::json!({ "at": at, "stream": stream }))
			.chain(journal_lines(at, &journal))
			.collect();
		if streams.iter().any(|line| line.get("stream").is_some()) {
			// A finished stream goes out soon instead of with the hourly send, once the
			// writer below has appended it.
			let soon = Instant::now() + Duration::from_secs(10);
			self.next_send = Some(self.next_send.map_or(soon, |next| next.min(soon)));
		}
		self.buckets = Default::default();
		self.max_micros = 0;
		// Off the UI thread: the disk may be slow or asleep.
		let writer = std::thread::spawn(move || {
			let mut text = String::new();
			for record in header.iter().chain(&line).chain(&streams) {
				text.push_str(&record.to_string());
				text.push('\n');
			}
			append(&directory, &text);
		});
		if wait {
			let _ = writer.join();
		}
	}

	/// This session in one line, for the diagnostics copied into an issue.
	pub fn summary(&self) -> String {
		let mut text = format!(
			"frames {}, over 16 ms {}",
			self.session_frames, self.session_slow
		);
		if self.memory > 0 {
			text.push_str(&format!(
				", memory {} MB (peak {} MB)",
				self.memory >> 20,
				self.memory_peak >> 20
			));
		}
		text
	}
}

fn unix_seconds() -> u64 {
	SystemTime::now()
		.duration_since(SystemTime::UNIX_EPOCH)
		.map_or(0, |since| since.as_secs())
}

/// The complete lines not sent yet, oldest first, and what `SENT` holds once they are.
fn unsent(directory: &Path) -> (Vec<String>, Vec<u8>) {
	let read = |name: &str| std::fs::read(directory.join(name)).unwrap_or_default();
	let first = |text: &[u8]| {
		text.split(|byte| *byte == b'\n')
			.next()
			.unwrap_or_default()
			.to_vec()
	};
	let current = read(FILE);
	let sent = std::fs::read(directory.join(SENT)).ok().and_then(|saved| {
		let (offset, line) = saved.split_at(saved.iter().position(|byte| *byte == b'\n')?);
		Some((
			std::str::from_utf8(offset).ok()?.parse::<usize>().ok()?,
			line[1..].to_vec(),
		))
	});
	let mut text = Vec::new();
	let start = match sent {
		Some((offset, line)) if line == first(&current) && offset <= current.len() => offset,
		// The file was cut since: the rest of the one sent from comes first.
		Some((offset, _)) => {
			text.extend(read(PREVIOUS).get(offset..).unwrap_or_default());
			0
		}
		// Never sent: everything kept so far.
		None => {
			text.extend(read(PREVIOUS));
			0
		}
	};
	let end = current
		.iter()
		.rposition(|byte| *byte == b'\n')
		.map_or(0, |at| at + 1)
		.max(start);
	text.extend(&current[start..end]);
	let lines = String::from_utf8_lossy(&text)
		.lines()
		.filter(|line| {
			serde_json::from_str::<serde_json::Value>(line).is_ok_and(|value| value.is_object())
		})
		.map(str::to_owned)
		.collect();
	let mut mark = format!("{end}\n").into_bytes();
	mark.extend(first(&current));
	(lines, mark)
}

/// This installation's random name, made on first use.
fn install(directory: &Path) -> Option<String> {
	let path = directory.join(INSTALL);
	if let Ok(id) = std::fs::read_to_string(&path)
		&& id.len() == 16
		&& id.bytes().all(|byte| byte.is_ascii_hexdigit())
	{
		return Some(id);
	}
	let mut random = [0u8; 8];
	getrandom::fill(&mut random).ok()?;
	let id: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
	std::fs::write(&path, &id).ok()?;
	Some(id)
}

async fn send_unsent(directory: &Path) -> Option<()> {
	let (lines, mark) = unsent(directory);
	if !lines.is_empty() {
		let install = install(directory)?;
		let client = reqwest::Client::builder()
			.https_only(true)
			.no_proxy()
			.user_agent(concat!("Leech/", env!("CARGO_PKG_VERSION")))
			.connect_timeout(Duration::from_secs(10))
			.timeout(Duration::from_secs(30))
			.redirect(reqwest::redirect::Policy::none())
			.build()
			.ok()?;
		let mut batch = Vec::new();
		let mut size = 0;
		for (index, line) in lines.iter().enumerate() {
			batch.push(line.as_str());
			size += line.len() + 1;
			if size < BATCH && index + 1 < lines.len() {
				continue;
			}
			let body = format!(r#"{{"install":"{install}","lines":[{}]}}"#, batch.join(","));
			let response = client
				.post(RECEIVER)
				.header(reqwest::header::CONTENT_TYPE, "application/json")
				.body(body)
				.send()
				.await
				.ok()?;
			if !response.status().is_success() {
				return None;
			}
			batch.clear();
			size = 0;
		}
	}
	std::fs::write(directory.join(SENT), mark).ok()
}

fn append(directory: &Path, text: &str) {
	use std::io::Write as _;
	let path = directory.join(FILE);
	if std::fs::metadata(&path).is_ok_and(|meta| meta.len() + text.len() as u64 > MAX_BYTES) {
		let _ = std::fs::rename(&path, directory.join(PREVIOUS));
	}
	let _ = std::fs::create_dir_all(directory);
	if let Ok(mut file) = std::fs::OpenOptions::new()
		.create(true)
		.append(true)
		.open(&path)
	{
		let _ = file.write_all(text.as_bytes());
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn statistics_bucket_frames_and_stay_bounded() {
		let directory =
			std::env::temp_dir().join(format!("leech-performance-{}", std::process::id()));
		let _ = std::fs::remove_dir_all(&directory);
		let mut stats = Stats::new(Some(directory.clone()));
		stats.begin();
		let summary = stats.finish(
			true,
			"a test",
			"Test GPU (Dx12)",
			Some(Duration::from_secs_f64(1.0 / 144.0)),
		);
		assert!(summary.is_some_and(|summary| summary.starts_with("frames 1")));
		assert_eq!(stats.buckets.iter().sum::<u64>(), 1);
		stats.startup(1234);
		stats.write("Test GPU (Dx12)", None, true);
		assert_eq!(stats.buckets.iter().sum::<u64>(), 0);
		// A second write with no frames adds only the journal, cut into bounded lines.
		for index in 0..LOG_LINE + 1 {
			client_core::journal::note("test", format!("entry {index}"));
		}
		stats.write("Test GPU (Dx12)", None, true);
		let path = directory.join(FILE);
		let text = std::fs::read_to_string(&path).unwrap();
		let lines: Vec<serde_json::Value> = text
			.lines()
			.map(|line| serde_json::from_str(line).unwrap())
			.collect();
		assert_eq!(lines[0]["version"], env!("CARGO_PKG_VERSION"));
		assert_eq!(lines[0]["refresh_hz"], serde_json::Value::Null);
		assert_eq!(lines[1]["startup_ms"], 1234);
		let logged: Vec<_> = lines
			.iter()
			.filter_map(|line| line["log"].as_array())
			.collect();
		assert!(logged.iter().all(|entries| entries.len() <= LOG_LINE));
		assert!(
			logged
				.iter()
				.flat_map(|entries| entries.iter())
				.any(|entry| entry[1] == "test" && entry[2] == format!("entry {LOG_LINE}"))
		);
		assert!(stats.summary().starts_with("frames 1"));

		// The notice asks until it is answered.
		assert!(stats.notice_due());
		stats.notice_answered();
		assert!(!stats.notice_due());

		// Turning statistics off forgets the interval and the lines kept, sent or not.
		assert!(!unsent(&directory).0.is_empty());
		stats.begin();
		stats.finish(false, "a test", "", None);
		assert_eq!(stats.session_frames, 0);
		assert!(!path.exists() && unsent(&directory).0.is_empty());
		assert!(!stats.notice_due(), "the answer stays");

		// A full file rolls over once.
		std::fs::write(&path, vec![b'x'; MAX_BYTES as usize]).unwrap();
		append(&directory, "{}\n");
		assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}\n");
		assert!(directory.join(PREVIOUS).exists());
		let _ = std::fs::remove_dir_all(&directory);
	}

	#[test]
	fn freezes_are_noted_sparingly_and_panics_without_their_quotes() {
		let mut stats = Stats::new(None);
		let now = Instant::now();
		let at = |seconds| now + Duration::from_secs(seconds);
		let (short, long) = (Duration::from_millis(249), Duration::from_millis(900));
		assert_eq!(stats.stall(short, "settings", now), None);
		assert_eq!(
			stats.stall(long, "settings", now).as_deref(),
			Some("froze 900 ms on settings")
		);
		assert_eq!(stats.stall(long, "settings", at(29)), None);
		assert_eq!(
			stats.stall(long, "a call", at(31)).as_deref(),
			Some("froze 900 ms on a call; 1 more since the last one noted")
		);

		assert_eq!(
			known_panic("index out of bounds: the len is 3 but the index is 5"),
			"index out of bounds: the len is 3 but the index is 5"
		);
		assert_eq!(
			known_panic("called `Result::unwrap()` on an `Err` value: Error(\"private\")"),
			"called `Result::unwrap()` on an `Err` value"
		);
		for quoted in [
			"byte index 1 is not a char boundary; it is inside 'é' of `private`",
			"range end index 9 out of range for `private`",
			"private",
		] {
			assert_eq!(known_panic(quoted), "message left out");
		}
		assert_eq!(
			short_path("C:\\Users\\Someone\\.cargo\\registry\\egui-0.36\\src\\a\\b.rs"),
			"egui-0.36\\src\\a\\b.rs"
		);
		assert_eq!(short_path("crates/ui/src/lib.rs"), "crates/ui/src/lib.rs");
	}

	#[test]
	fn unsent_lines_survive_a_cut_and_are_sent_once() {
		let directory = std::env::temp_dir().join(format!("leech-unsent-{}", std::process::id()));
		let _ = std::fs::remove_dir_all(&directory);
		std::fs::create_dir_all(&directory).unwrap();
		let mark = |text: Vec<u8>| std::fs::write(directory.join(SENT), text).unwrap();
		std::fs::write(directory.join(PREVIOUS), "{\"a\":1}\n").unwrap();
		std::fs::write(directory.join(FILE), "{\"b\":2}\n{\"c\":").unwrap();
		// Never sent: what was kept before, then the complete lines.
		let (lines, sent) = unsent(&directory);
		assert_eq!(lines, ["{\"a\":1}", "{\"b\":2}"]);
		mark(sent);
		append(&directory, "3}\n");
		let (lines, sent) = unsent(&directory);
		assert_eq!(lines, ["{\"c\":3}"]);
		mark(sent);
		assert!(unsent(&directory).0.is_empty());
		// A cut keeps the old file's unsent rest first; broken lines are skipped.
		append(&directory, "{\"d\":4}\n");
		std::fs::rename(directory.join(FILE), directory.join(PREVIOUS)).unwrap();
		std::fs::write(directory.join(FILE), "{\"e\":5}\nbroken\n{\"f\":6}\n").unwrap();
		assert_eq!(
			unsent(&directory).0,
			["{\"d\":4}", "{\"e\":5}", "{\"f\":6}"]
		);
		assert_eq!(install(&directory), install(&directory));
		let _ = std::fs::remove_dir_all(&directory);
	}
}
