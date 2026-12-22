//! Incoming H.264 video: RFC 6184 depacketizing per remote SSRC and software decoding on a
//! dedicated thread. Frames stay bounded (1080p RGBA) and no video is ever written to disk.
//! Discord's video signaling is unofficial; live interoperability is unverified.
use std::{
	collections::{BTreeMap, HashMap},
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, AtomicU64, Ordering},
		mpsc::{Receiver, SyncSender, TrySendError, sync_channel},
	},
	time::{Duration, Instant},
};

/// Users whose decoder hit undecodable data; the transport turns these into keyframe requests.
pub(crate) type Lost = Arc<Mutex<Vec<u64>>>;

/// Largest reassembled (still DAVE-encrypted) access unit accepted from one remote sender.
pub const MAX_FRAME_BYTES: usize = 2 * 1024 * 1024 + 64 * 1024;
/// Remote video senders tracked per transport; Discord forwards at most a few at once.
pub const MAX_SOURCES: usize = 16;
/// Decoders kept alive at once; each holds reference pictures for one remote user.
const MAX_DECODERS: usize = 8;
const QUEUE_BYTES: usize = 16 * 1024 * 1024;
/// Up to 4K: remote control sends the host's own pixels, and Discord streams go up to 4K.
const MAX_WIDTH: u32 = 3840;
const MAX_PIXELS: u64 = 3840 * 2160;
const START_CODE: [u8; 4] = [0, 0, 0, 1];
/// A picture queued longer than this is late: decoded to keep its references whole, but
/// shown only when no newer picture of that source waits behind it.
const MAX_DECODE_AGE: Duration = Duration::from_millis(150);
/// Past this the backlog is dropped and a keyframe asked for instead.
const MAX_BACKLOG_AGE: Duration = Duration::from_millis(500);
/// How long packets behind a sequence gap wait for a retransmission before the picture is
/// given up and a keyframe requested instead.
const REPAIR_WAIT: Duration = Duration::from_millis(250);
/// NACK resend interval and attempts per missing packet.
const NACK_RETRY: Duration = Duration::from_millis(80);
const NACK_TRIES: u8 = 3;
/// Packets and bytes held behind gaps per source: about a second of 1080p60 video.
const MAX_HELD_PACKETS: usize = 1024;
const MAX_HELD_BYTES: usize = 2 * 1024 * 1024;
/// Sequence numbers named per NACK packet.
pub(crate) const MAX_NACKS: usize = 64;

/// One decoded remote picture in the decoder's native layout (NV12 or I420 on every
/// current backend); the renderer converts colour.
pub struct RemoteFrame<'a> {
	pub user: u64,
	pub picture: platform::video::Picture<&'a [u8]>,
}
pub type VideoSink = Arc<dyn Fn(RemoteFrame<'_>) + Send + Sync>;

pub(crate) struct DecoderQueue {
	send: SyncSender<Decode>,
	#[cfg(test)]
	worker: Option<(std::thread::JoinHandle<()>, Receiver<()>)>,
	bytes: Arc<tokio::sync::Semaphore>,
	// One cancellable lifetime per user; queued frames keep the old lifetime on restart.
	// This table has at most MAX_SOURCES entries. Old tokens survive only in the
	// bounded frame queue/worker and decoder callbacks, never an accumulating tombstone list.
	active: Mutex<HashMap<u64, Arc<AtomicBool>>>,
	/// Decoded pictures delivered to the sink and decoder failures, for diagnostics only.
	pub counters: Arc<DecoderCounters>,
}

#[cfg(test)]
impl Drop for DecoderQueue {
	fn drop(&mut self) {
		let Some((worker, completed)) = self.worker.take() else {
			return;
		};
		// Close the queue before waiting: the native decoder is owned by this worker.
		drop(std::mem::replace(&mut self.send, sync_channel(0).0));
		assert!(
			!matches!(
				completed.recv_timeout(Duration::from_secs(5)),
				Err(std::sync::mpsc::RecvTimeoutError::Timeout)
			),
			"Video decoder did not terminate after its queue closed"
		);
		worker.join().expect("Video decoder worker panicked");
	}
}

#[derive(Default)]
pub(crate) struct DecoderCounters {
	pub pictures: AtomicU64,
	pub errors: AtomicU64,
	pub hardware: AtomicU64,
	pub software: AtomicU64,
	pub queue_ms: AtomicU64,
	pub stale: AtomicU64,
}

/// A cleartext Annex-B access unit handed to the decoder thread.
pub(crate) struct Encoded {
	pub user: u64,
	pub data: Vec<u8>,
	pub keyframe: bool,
}

enum Decode {
	Frame(
		Encoded,
		tokio::sync::OwnedSemaphorePermit,
		Instant,
		Arc<AtomicBool>,
	),
	Wake,
	#[cfg(test)]
	Barrier(SyncSender<usize>),
}

/// True when the cleartext Annex-B access unit carries both an SPS and a PPS, so a freshly
/// created decoder can start from it.
pub(crate) fn has_parameter_sets(frame: &[u8]) -> bool {
	let (mut sps, mut pps) = (false, false);
	let mut at = 0;
	while at + 4 <= frame.len() {
		let size = if frame[at..].starts_with(&[0, 0, 0, 1]) {
			4
		} else if frame[at..].starts_with(&[0, 0, 1]) {
			3
		} else {
			at += 1;
			continue;
		};
		match frame.get(at + size).map(|nal| nal & 0x1f) {
			Some(7) => sps = true,
			Some(8) => pps = true,
			_ => {}
		}
		at += size;
	}
	sps && pps
}

/// True when the cleartext Annex-B access unit carries an IDR slice.
pub(crate) fn is_keyframe(frame: &[u8]) -> bool {
	let mut at = 0;
	while at + 4 <= frame.len() {
		let size = if frame[at..].starts_with(&[0, 0, 0, 1]) {
			4
		} else if frame[at..].starts_with(&[0, 0, 1]) {
			3
		} else {
			at += 1;
			continue;
		};
		if frame.get(at + size).is_some_and(|nal| nal & 0x1f == 5) {
			return true;
		}
		at += size;
	}
	false
}

/// Reassembles RTP payloads of one SSRC into Annex-B access units (single NAL, STAP-A, FU-A).
#[derive(Default)]
pub(crate) struct Assembler {
	timestamp: u32,
	next_sequence: Option<u16>,
	frame: Vec<u8>,
	fragmenting: bool,
	broken: bool,
	started: bool,
	// Preserve loss across frame resets until Receivers schedules recovery.
	lost: bool,
	// Only packets of the current picture; the next timestamp expires missing fragments.
	pending: Vec<(u16, bool, Vec<u8>)>,
	pending_bytes: usize,
}
impl Assembler {
	/// Feed one packet; returns a complete access unit when the marker closes an intact frame.
	pub fn push(
		&mut self,
		sequence: u16,
		timestamp: u32,
		marker: bool,
		payload: &[u8],
	) -> Option<Vec<u8>> {
		if payload.is_empty() {
			// Padding-only packets (bandwidth probes) take a sequence number but carry no media.
			if self
				.next_sequence
				.is_none_or(|expected| expected == sequence)
			{
				self.next_sequence = Some(sequence.wrapping_add(1));
			}
			return None;
		}
		if let Some(expected) = self.next_sequence {
			let distance = sequence.wrapping_sub(expected);
			if distance >= 32768 {
				return None;
			} // Duplicate or late retransmission.
			if distance != 0 && self.started && timestamp == self.timestamp {
				if self.pending.iter().any(|(seq, _, _)| *seq == sequence) {
					return None;
				}
				if distance < 128
					&& self.pending.len() < 128
					&& payload.len() <= 4096
					&& self.pending_bytes + payload.len() <= 256 * 1024
				{
					self.pending_bytes += payload.len();
					self.pending.push((sequence, marker, payload.to_vec()));
					return None;
				}
				self.pending.clear();
				self.pending_bytes = 0;
			}
		}
		if timestamp != self.timestamp {
			self.pending.clear();
			self.pending_bytes = 0;
		}
		let mut complete = self.push_ordered(sequence, timestamp, marker, payload);
		while complete.is_none() {
			let Some(index) = self
				.pending
				.iter()
				.position(|(seq, _, _)| Some(*seq) == self.next_sequence)
			else {
				break;
			};
			let (seq, marker, payload) = self.pending.swap_remove(index);
			self.pending_bytes -= payload.len();
			complete = self.push_ordered(seq, timestamp, marker, &payload);
		}
		complete
	}
	fn push_ordered(
		&mut self,
		sequence: u16,
		timestamp: u32,
		marker: bool,
		payload: &[u8],
	) -> Option<Vec<u8>> {
		if self.started && timestamp != self.timestamp {
			// A new picture started before the previous marker arrived: drop the partial one.
			self.lost = true;
			self.reset_frame();
			self.timestamp = timestamp;
		}
		if !self.started {
			self.started = true;
			self.timestamp = timestamp;
		}
		if self
			.next_sequence
			.is_some_and(|expected| expected != sequence)
		{
			self.broken = true;
		}
		self.next_sequence = Some(sequence.wrapping_add(1));
		if !self.broken && self.append(payload).is_err() {
			self.broken = true;
		}
		self.lost |= self.broken;
		if !marker {
			return None;
		}
		let complete = (!self.broken && !self.fragmenting && !self.frame.is_empty())
			.then(|| std::mem::take(&mut self.frame));
		self.lost |= complete.is_none();
		self.reset_frame();
		self.started = false;
		complete
	}
	fn reset_frame(&mut self) {
		self.frame.clear();
		if self.frame.capacity() > 256 * 1024 {
			self.frame = Vec::new();
		}
		self.fragmenting = false;
		self.broken = false;
	}
	fn extend(&mut self, parts: &[&[u8]]) -> Result<(), ()> {
		let total: usize = parts.iter().map(|part| part.len()).sum();
		if self.frame.len() + total > MAX_FRAME_BYTES {
			return Err(());
		}
		if self.frame.len() + total > self.frame.capacity()
			&& self.frame.capacity().saturating_mul(2) > MAX_FRAME_BYTES
		{
			self.frame.reserve_exact(MAX_FRAME_BYTES - self.frame.len());
		}
		for part in parts {
			self.frame.extend_from_slice(part);
		}
		Ok(())
	}
	fn append(&mut self, payload: &[u8]) -> Result<(), ()> {
		let Some(&indicator) = payload.first() else {
			return Err(());
		};
		match indicator & 0x1f {
			1..=23 => {
				if self.fragmenting {
					return Err(());
				}
				self.extend(&[&START_CODE, payload])
			}
			24 => {
				if self.fragmenting {
					return Err(());
				}
				let mut at = 1;
				while at < payload.len() {
					if at + 2 > payload.len() {
						return Err(());
					}
					let size = usize::from(u16::from_be_bytes([payload[at], payload[at + 1]]));
					at += 2;
					if size == 0 || at + size > payload.len() {
						return Err(());
					}
					self.extend(&[&START_CODE, &payload[at..at + size]])?;
					at += size;
				}
				Ok(())
			}
			28 => {
				if payload.len() < 2 {
					return Err(());
				}
				let header = payload[1];
				let start = header & 0x80 != 0;
				let end = header & 0x40 != 0;
				if start == self.fragmenting {
					return Err(());
				}
				if start {
					let nal_header = (indicator & 0xe0) | (header & 0x1f);
					self.extend(&[&START_CODE, &[nal_header], &payload[2..]])?;
				} else {
					self.extend(&[&payload[2..]])?;
				}
				self.fragmenting = !end;
				Ok(())
			}
			_ => Err(()),
		}
	}
}

struct Held {
	timestamp: u32,
	marker: bool,
	payload: Vec<u8>,
}

struct Missing {
	since: Instant,
	nacked: Option<Instant>,
	tries: u8,
}

/// Restores RTP order for one source and holds packets behind a gap while NACKs ask for the
/// missing ones, so a lost packet costs one round trip instead of a frozen picture until the
/// next keyframe. In-order packets pass straight through.
#[derive(Default)]
pub(crate) struct Repair {
	/// Extended sequence number of the next packet the assembler needs.
	next: Option<u64>,
	newest: u64,
	held: BTreeMap<u64, Held>,
	held_bytes: usize,
	missing: BTreeMap<u64, Missing>,
}

#[derive(Default)]
struct RepairOutcome {
	lost: u64,
	repaired: u64,
	unrepaired: u64,
}

type Deliver<'a> = dyn FnMut(u16, u32, bool, &[u8]) + 'a;

impl Repair {
	/// Feed one packet; `deliver` receives packets in sequence order. A gap that outlived
	/// `REPAIR_WAIT` is skipped, which the assembler then sees as loss.
	fn push(
		&mut self,
		sequence: u16,
		timestamp: u32,
		marker: bool,
		payload: &[u8],
		now: Instant,
		deliver: &mut Deliver<'_>,
	) -> RepairOutcome {
		let mut outcome = RepairOutcome::default();
		let Some(next) = self.next else {
			// Far from zero, so packets reordered before the first one never underflow.
			self.newest = (1 << 32) + u64::from(sequence);
			self.next = Some(self.newest + 1);
			deliver(sequence, timestamp, marker, payload);
			return outcome;
		};
		let ext = next.wrapping_add_signed(i64::from(sequence.wrapping_sub(next as u16) as i16));
		if ext < next || self.held.contains_key(&ext) {
			return outcome;
		}
		outcome.repaired = u64::from(self.missing.remove(&ext).is_some());
		if ext == next && self.held.is_empty() {
			self.next = Some(next + 1);
			self.newest = self.newest.max(ext);
			deliver(sequence, timestamp, marker, payload);
			return outcome;
		}
		if ext - next >= MAX_HELD_PACKETS as u64 {
			// The sender restarted or a long outage passed: no repair bridges this.
			outcome.unrepaired = self.skip(u64::MAX, deliver);
			outcome.unrepaired += self.missing.len() as u64;
			self.missing.clear();
			self.next = Some(ext + 1);
			self.newest = ext;
			deliver(sequence, timestamp, marker, payload);
			return outcome;
		}
		for gap in (self.newest + 1).max(next)..ext {
			self.missing.insert(
				gap,
				Missing {
					since: now,
					nacked: None,
					tries: 0,
				},
			);
			outcome.lost += 1;
		}
		self.newest = self.newest.max(ext);
		self.held_bytes += payload.len();
		self.held.insert(
			ext,
			Held {
				timestamp,
				marker,
				payload: payload.to_vec(),
			},
		);
		self.drain(deliver);
		outcome.unrepaired += self.expire(now, deliver);
		outcome
	}

	/// Give up gaps older than `REPAIR_WAIT`, or the oldest ones while over the hold limits.
	fn expire(&mut self, now: Instant, deliver: &mut Deliver<'_>) -> u64 {
		let mut given_up = 0;
		while let Some(missing) = self.missing.first_key_value().map(|(_, missing)| missing)
			&& (now.saturating_duration_since(missing.since) >= REPAIR_WAIT
				|| self.held.len() > MAX_HELD_PACKETS
				|| self.held_bytes > MAX_HELD_BYTES)
		{
			let Some(&resume) = self.held.keys().next() else {
				break;
			};
			given_up += self.skip(resume, deliver);
		}
		given_up
	}

	/// Skip the gaps before `resume`, or every gap for `u64::MAX`, delivering what is held.
	fn skip(&mut self, resume: u64, deliver: &mut Deliver<'_>) -> u64 {
		let mut given_up = 0;
		while let Some(&key) = self.held.keys().next()
			&& key <= resume
		{
			let kept = self.missing.split_off(&key);
			given_up += std::mem::replace(&mut self.missing, kept).len() as u64;
			self.next = Some(key);
			self.drain(deliver);
			if resume != u64::MAX {
				break;
			}
		}
		given_up
	}

	fn drain(&mut self, deliver: &mut Deliver<'_>) {
		let Some(mut next) = self.next else { return };
		while let Some(entry) = self.held.first_entry()
			&& *entry.key() == next
		{
			let held = entry.remove();
			self.held_bytes -= held.payload.len();
			deliver(next as u16, held.timestamp, held.marker, &held.payload);
			next += 1;
		}
		self.next = Some(next);
	}

	/// Missing sequence numbers due a NACK now: at once, then every `NACK_RETRY` up to
	/// `NACK_TRIES` times. A reordered packet costs at most one needless resend.
	fn nacks(&mut self, now: Instant, out: &mut Vec<u16>) {
		for (&ext, missing) in &mut self.missing {
			if out.len() >= MAX_NACKS {
				break;
			}
			let due = missing.nacked.is_none_or(|at| {
				missing.tries < NACK_TRIES && now.saturating_duration_since(at) >= NACK_RETRY
			});
			if due {
				missing.nacked = Some(now);
				missing.tries += 1;
				out.push(ext as u16);
			}
		}
	}
}

/// Packet order repair and picture reassembly for one remote video source.
#[derive(Default)]
pub(crate) struct Track {
	repair: Repair,
	assembler: Assembler,
}

/// Remote video SSRC ownership and per-source reassembly for one media transport.
#[derive(Default)]
pub(crate) struct Receivers {
	sources: Vec<(u32, u64, Track)>,
	rtx: Vec<(u32, u32)>,
	/// Users whose decoder lost a reference picture; only a keyframe restarts their video.
	awaiting_keyframe: Vec<u64>,
	/// Users asked for a keyframe only because their video stalled. Nothing was lost, so
	/// their predictions keep decoding: gating them would discard every picture after the
	/// keyframe that should end the stall, and keep the stall alive.
	refresh: Vec<u64>,
	/// Depacketizer outcomes since the last `take_stats`, for diagnostics.
	stats: ReceiveStats,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct ReceiveStats {
	pub unknown_ssrc: u64,
	pub incomplete: u64,
	pub complete: u64,
	/// Packets found missing, recovered by retransmission, and given up.
	pub lost: u64,
	pub repaired: u64,
	pub unrepaired: u64,
}
impl Receivers {
	/// Bind an announced video SSRC to a user; zero clears that user's sources.
	pub fn announce(&mut self, user: u64, ssrc: u32) -> Result<(), &'static str> {
		if ssrc == 0 {
			self.remove(user);
			return Ok(());
		}
		if let Some(entry) = self.sources.iter_mut().find(|(s, _, _)| *s == ssrc) {
			if entry.1 != user {
				entry.1 = user;
				entry.2 = Track::default();
				self.rtx.retain(|(_, media)| *media != ssrc);
			}
			return Ok(());
		}
		if self.sources.len() >= MAX_SOURCES {
			return Err("Voice channel announces more video sources than supported");
		}
		self.sources.push((ssrc, user, Track::default()));
		self.require_keyframe(user);
		Ok(())
	}
	pub fn remove(&mut self, user: u64) {
		self.retain_user_sources(user, &[]);
	}
	/// Reconcile a complete stream announcement without resetting unchanged assemblers.
	pub fn retain_user_sources(&mut self, user: u64, keep: &[u32]) {
		self.sources
			.retain(|(ssrc, owner, _)| *owner != user || keep.contains(ssrc));
		self.rtx
			.retain(|(_, media)| self.sources.iter().any(|(ssrc, _, _)| ssrc == media));
		if !self.sources.iter().any(|(_, owner, _)| *owner == user) {
			self.awaiting_keyframe.retain(|u| *u != user);
			self.refresh.retain(|u| *u != user);
		}
	}
	pub fn announce_rtx(&mut self, media: u32, rtx: u32) -> Result<(), &'static str> {
		if media == 0 || rtx == 0 {
			self.rtx.retain(|(_, source)| *source != media);
			return Ok(());
		}
		if !self.sources.iter().any(|(ssrc, _, _)| *ssrc == media)
			|| self.sources.iter().any(|(ssrc, _, _)| *ssrc == rtx)
			|| self
				.rtx
				.iter()
				.any(|(known, source)| *known == rtx && *source != media)
		{
			return Err("Invalid video retransmission SSRC");
		}
		self.rtx.retain(|(_, source)| *source != media);
		if self.rtx.len() >= MAX_SOURCES {
			return Err("Too many video retransmission sources");
		}
		self.rtx.push((rtx, media));
		Ok(())
	}
	/// RFC 4588: RTX payload starts with the original sequence number.
	pub fn restore_rtx(&self, ssrc: u32, payload: &mut Vec<u8>) -> Option<(u32, u16)> {
		let (_, media) = self.rtx.iter().find(|(rtx, _)| *rtx == ssrc)?;
		if payload.len() < 3 {
			return None;
		}
		let sequence = u16::from_be_bytes([payload[0], payload[1]]);
		payload.drain(..2);
		Some((*media, sequence))
	}
	/// A dropped or undecodable picture invalidates every later prediction until an IDR.
	pub fn require_keyframe(&mut self, user: u64) {
		if !self.awaiting_keyframe.contains(&user) {
			self.awaiting_keyframe.push(user);
		}
	}
	/// Adopt decoder-side losses so a keyframe gets requested for them too.
	pub fn absorb(&mut self, lost: &Lost) {
		if let Ok(mut lost) = lost.try_lock() {
			for user in lost.drain(..) {
				self.require_keyframe(user);
			}
		}
	}
	/// One video SSRC per user still waiting for a keyframe, for Picture Loss Indications.
	pub fn keyframe_requests(&self) -> impl Iterator<Item = u32> + '_ {
		let refresh = self
			.refresh
			.iter()
			.filter(|user| !self.awaiting_keyframe.contains(user));
		self.awaiting_keyframe
			.iter()
			.chain(refresh)
			.filter_map(|user| {
				self.sources
					.iter()
					.find(|(_, u, _)| u == user)
					.map(|(ssrc, _, _)| *ssrc)
			})
	}
	/// Whether this video source was announced.
	pub fn has_source(&self, ssrc: u32) -> bool {
		self.sources.iter().any(|(known, _, _)| *known == ssrc)
	}
	/// Whether any sender still owes this receiver a keyframe.
	pub fn awaiting(&self) -> bool {
		!self.awaiting_keyframe.is_empty()
	}
	/// Whether any video source has been announced for this connection.
	pub fn has_sources(&self) -> bool {
		!self.sources.is_empty()
	}
	/// Ask every announced sender for a keyframe. Used when video stops without the
	/// depacketizer seeing loss, which no per-picture signal would ever reveal.
	pub fn require_all_keyframes(&mut self) {
		for index in 0..self.sources.len() {
			self.require_keyframe(self.sources[index].1);
		}
	}
	/// Ask every announced sender for a keyframe without gating predictions. For a stall
	/// that no loss explains: the reference chain is intact, so pictures may resume either
	/// way, and a slow keyframe answer must not discard the predictions that follow it.
	pub fn request_all_keyframes(&mut self) {
		for (_, user, _) in &self.sources {
			if !self.refresh.contains(user) {
				self.refresh.push(*user);
			}
		}
	}
	/// Drains the depacketizer counters.
	pub fn take_stats(&mut self) -> ReceiveStats {
		std::mem::take(&mut self.stats)
	}
	/// Whether a decoded access unit may be decoded: keyframes always, predictions only
	/// while the reference chain is intact.
	pub fn accept(&mut self, user: u64, keyframe: bool) -> bool {
		if keyframe {
			self.awaiting_keyframe.retain(|u| *u != user);
			self.refresh.retain(|u| *u != user);
			return true;
		}
		!self.awaiting_keyframe.contains(&user)
	}
	/// Returns the owning user and each complete encrypted access unit this packet closes:
	/// several when a retransmission fills a gap that held later pictures back.
	pub fn push(
		&mut self,
		ssrc: u32,
		sequence: u16,
		timestamp: u32,
		marker: bool,
		payload: &[u8],
		now: Instant,
	) -> Vec<(u64, Vec<u8>)> {
		let Some((_, user, track)) = self.sources.iter_mut().find(|(s, _, _)| *s == ssrc) else {
			self.stats.unknown_ssrc += 1;
			return Vec::new();
		};
		let user = *user;
		let (mut frames, mut lost) = (Vec::new(), false);
		let Track { repair, assembler } = track;
		let outcome = repair.push(
			sequence,
			timestamp,
			marker,
			payload,
			now,
			&mut |sequence, timestamp, marker, payload| {
				if let Some(frame) = assembler.push(sequence, timestamp, marker, payload) {
					frames.push((user, frame));
				}
				lost |= std::mem::take(&mut assembler.lost);
			},
		);
		self.stats.lost += outcome.lost;
		self.stats.repaired += outcome.repaired;
		self.stats.unrepaired += outcome.unrepaired;
		self.stats.incomplete += u64::from(lost);
		self.stats.complete += frames.len() as u64;
		if lost {
			self.require_keyframe(user);
		}
		frames
	}

	/// Sequence numbers to NACK now, per media SSRC.
	pub fn nacks(&mut self, now: Instant) -> Vec<(u32, Vec<u16>)> {
		let mut requests = Vec::new();
		for (ssrc, _, track) in &mut self.sources {
			let mut missing = Vec::new();
			track.repair.nacks(now, &mut missing);
			if !missing.is_empty() {
				requests.push((*ssrc, missing));
			}
		}
		requests
	}
}

/// Decoder thread: cleartext access units in, bounded RGBA frames out through the sink.
/// Dropping the returned sender ends the thread and releases every decoder.
pub(crate) fn spawn_decoder(sink: VideoSink) -> Result<(DecoderQueue, Lost), &'static str> {
	// Keep short bursts; a late backlog is decoded quickly and only its newest picture shown.
	let (send, receive) = sync_channel(16);
	let lost: Lost = Arc::new(Mutex::new(Vec::new()));
	let report = lost.clone();
	let counters = Arc::new(DecoderCounters::default());
	let thread_counters = counters.clone();
	#[cfg(test)]
	let (completed, completion) = sync_channel(1);
	let worker = std::thread::Builder::new()
		.name("remote-video".into())
		.spawn(move || {
			decode_loop(receive, sink, report, thread_counters, true);
			// Signal only after every decoder and native runtime has been released.
			#[cfg(test)]
			let _ = completed.send(());
		})
		.map_err(|_| "Could not start the video decoder thread")?;
	#[cfg(not(test))]
	drop(worker);
	Ok((
		DecoderQueue {
			send,
			#[cfg(test)]
			worker: Some((worker, completion)),
			bytes: Arc::new(tokio::sync::Semaphore::new(QUEUE_BYTES)),
			active: Mutex::new(HashMap::new()),
			counters,
		},
		lost,
	))
}

/// RFC 4585 Picture Loss Indication asking the media server for a fresh keyframe.
pub(crate) fn pli(sender: u32, media: u32) -> ([u8; 8], [u8; 4]) {
	let mut header = [0x81, 206, 0, 2, 0, 0, 0, 0];
	header[4..].copy_from_slice(&sender.to_be_bytes());
	(header, media.to_be_bytes())
}

/// RFC 4585 generic NACK for `missing` packets of `media`, given in ascending order. Each
/// entry names one packet and, in its mask, any of the sixteen after it.
pub(crate) fn nack(sender: u32, media: u32, missing: &[u16]) -> ([u8; 8], Vec<u8>) {
	let mut entries: Vec<(u16, u16)> = Vec::new();
	for &sequence in missing.iter().take(MAX_NACKS) {
		if let Some((first, mask)) = entries.last_mut() {
			let distance = sequence.wrapping_sub(*first);
			if (1..=16).contains(&distance) {
				*mask |= 1 << (distance - 1);
				continue;
			}
		}
		entries.push((sequence, 0));
	}
	let mut header = [0x81, 205, 0, 0, 0, 0, 0, 0];
	header[2..4].copy_from_slice(&(2 + entries.len() as u16).to_be_bytes());
	header[4..].copy_from_slice(&sender.to_be_bytes());
	let mut body = Vec::with_capacity(4 + entries.len() * 4);
	body.extend_from_slice(&media.to_be_bytes());
	for (first, mask) in entries {
		body.extend_from_slice(&first.to_be_bytes());
		body.extend_from_slice(&mask.to_be_bytes());
	}
	(header, body)
}

/// Queue a frame without blocking the transport. `Ok(false)` means the queue was full and
/// the frame dropped, so the caller must wait for the next keyframe.
pub(crate) fn offer(sender: &DecoderQueue, frame: Encoded) -> Result<bool, &'static str> {
	if frame.data.len() > MAX_FRAME_BYTES || frame.data.capacity() > QUEUE_BYTES {
		return Ok(false);
	}
	let Ok(permit) = sender
		.bytes
		.clone()
		.try_acquire_many_owned(frame.data.capacity() as u32)
	else {
		return Ok(false);
	};
	let active = {
		let mut users = sender
			.active
			.lock()
			.map_err(|_| "Video decoder state unavailable")?;
		if !users.contains_key(&frame.user) && users.len() >= MAX_SOURCES {
			return Ok(false);
		}
		users
			.entry(frame.user)
			.or_insert_with(|| Arc::new(AtomicBool::new(true)))
			.clone()
	};
	match sender
		.send
		.try_send(Decode::Frame(frame, permit, Instant::now(), active))
	{
		Ok(()) => Ok(true),
		Err(TrySendError::Full(_)) => Ok(false),
		Err(TrySendError::Disconnected(_)) => Err("Video decoder stopped"),
	}
}

/// Release one participant's decoder without blocking the media transport.
pub(crate) fn remove(sender: &DecoderQueue, user: u64) {
	if let Ok(mut users) = sender.active.lock()
		&& let Some(active) = users.remove(&user)
	{
		active.store(false, Ordering::Release);
	}
	// A full queue already wakes the worker; cancellation lives outside that queue.
	let _ = sender.send.try_send(Decode::Wake);
}

/// Drop decoders whose final SSRC disappeared, including SSRCs reassigned to another user.
pub(crate) fn retain_sources(sender: &DecoderQueue, receivers: &Receivers) {
	let mut cancelled = false;
	if let Ok(mut users) = sender.active.lock() {
		users.retain(|user, active| {
			let retained = receivers.sources.iter().any(|(_, owner, _)| owner == user);
			if !retained {
				active.store(false, Ordering::Release);
				cancelled = true;
			}
			retained
		});
	}
	if cancelled {
		let _ = sender.send.try_send(Decode::Wake);
	}
}

#[derive(Debug, PartialEq, Eq)]
enum DecodeError {
	/// The stream or decoder is unusable; the decoder is rebuilt at the next keyframe.
	Failed,
	/// The native queue is full; this access unit was dropped but the decoder is healthy.
	Busy,
}

/// Skip a user's predictions until a keyframe and report the loss so a PLI gets sent.
fn mark_broken(user: u64, broken: &mut Vec<u64>, lost: &Lost) {
	if !broken.contains(&user) && broken.len() < MAX_SOURCES {
		broken.push(user);
	}
	if let Ok(mut lost) = lost.lock()
		&& !lost.contains(&user)
		&& lost.len() < MAX_SOURCES
	{
		lost.push(user);
	}
}

/// Hardware decoding where the OS offers it; the software decoder is the fallback and the
/// only option on the other platforms. Hardware pictures reach the sink asynchronously.
enum Backend {
	Hardware(platform::video::live::H264Decoder),
	Software(openh264::decoder::Decoder),
}
impl Backend {
	fn new(
		prefer_hardware: bool,
		user: u64,
		sink: &VideoSink,
		counters: &Arc<DecoderCounters>,
		lifetime: &Arc<AtomicBool>,
	) -> Option<Self> {
		if prefer_hardware {
			let sink = sink.clone();
			let counters = counters.clone();
			let lifetime = lifetime.clone();
			let deliver: platform::video::LiveSink = Box::new(move |frame| {
				if lifetime.load(Ordering::Acquire)
					&& bounded(frame.width as usize, frame.height as usize).is_ok()
				{
					counters.pictures.fetch_add(1, Ordering::Relaxed);
					sink(RemoteFrame {
						user,
						picture: frame.borrow(),
					});
				}
			});
			if let Ok(decoder) = platform::video::live::H264Decoder::new(deliver) {
				return Some(Self::Hardware(decoder));
			}
		}
		openh264::decoder::Decoder::new().ok().map(Self::Software)
	}
	/// Feed one access unit. Software pictures are returned; hardware ones were already
	/// delivered to the sink. `scratch` is reused so no frame-sized buffer is zeroed per frame.
	fn decode(
		&mut self,
		data: &[u8],
		scratch: &mut Vec<u8>,
	) -> Result<Option<(u32, u32)>, DecodeError> {
		match self {
			Self::Hardware(decoder) => decoder.decode(data).map(|()| None).map_err(|error| {
				if error == platform::video::BUSY {
					DecodeError::Busy
				} else {
					DecodeError::Failed
				}
			}),
			Self::Software(decoder) => {
				let decoded = match decoder.decode(data) {
					Ok(Some(yuv)) => yuv,
					Ok(None) => return Ok(None),
					Err(_) => return Err(DecodeError::Failed),
				};
				use openh264::formats::YUVSource;
				let (width, height) = decoded.dimensions();
				let (w, h) = bounded(width, height).map_err(|()| DecodeError::Failed)?;
				let (chroma_width, chroma_height) = (width.div_ceil(2), height.div_ceil(2));
				let (luma_stride, cb_stride, cr_stride) = decoded.strides();
				// Shared across participants: clearing keeps the capacity when resolutions
				// alternate, and the planes are copied as-is (I420) for GPU colour conversion.
				scratch.clear();
				let bytes = platform::video::Layout::I420
					.len(w, h)
					.ok_or(DecodeError::Failed)?;
				// After `clear`, the exact reservation covers the whole picture.
				scratch.reserve_exact(bytes);
				platform::video::pack_plane(scratch, decoded.y(), luma_stride, width, height)
					.and_then(|()| {
						platform::video::pack_plane(
							scratch,
							decoded.u(),
							cb_stride,
							chroma_width,
							chroma_height,
						)
					})
					.and_then(|()| {
						platform::video::pack_plane(
							scratch,
							decoded.v(),
							cr_stride,
							chroma_width,
							chroma_height,
						)
					})
					.ok_or(DecodeError::Failed)?;
				Ok(Some((w, h)))
			}
		}
	}
	#[cfg(all(test, target_os = "macos"))]
	fn flush(&self) {
		if let Self::Hardware(decoder) = self {
			decoder.flush();
		}
	}
}

fn decode_loop(
	receive: Receiver<Decode>,
	sink: VideoSink,
	lost: Lost,
	counters: Arc<DecoderCounters>,
	prefer_hardware: bool,
) {
	let mut decoders: HashMap<u64, Backend> = HashMap::new();
	let mut active: HashMap<u64, Arc<AtomicBool>> = HashMap::new();
	// Users whose hardware decoder rejected the stream fall back to software.
	let mut software_only: Vec<u64> = Vec::new();
	// After a decode error, predictions are skipped until a keyframe rebuilds the references.
	let mut broken: Vec<u64> = Vec::new();
	let mut scratch = Vec::new();
	let mut next = None;
	while let Some(message) = next.take().or_else(|| receive.recv().ok()) {
		let had_active = !active.is_empty();
		active.retain(|user, lifetime| {
			let retained = lifetime.load(Ordering::Acquire);
			if !retained {
				decoders.remove(user);
				software_only.retain(|known| known != user);
				broken.retain(|known| known != user);
			}
			retained
		});
		// Only cancellation of the final lifetime releases scratch; decode errors keep reuse.
		if had_active && active.is_empty() {
			scratch = Vec::new();
		}
		decoder_counts(&decoders, &counters);
		let (frame, _permit, queued, lifetime) = match message {
			Decode::Frame(frame, permit, queued, lifetime) => (frame, permit, queued, lifetime),
			Decode::Wake => continue,
			#[cfg(test)]
			Decode::Barrier(done) => {
				let _ = done.send(scratch.capacity());
				continue;
			}
		};
		if !lifetime.load(Ordering::Acquire) || frame.data.len() > MAX_FRAME_BYTES {
			continue;
		}
		active.insert(frame.user, lifetime.clone());
		let age = queued.elapsed();
		counters.queue_ms.fetch_max(
			age.as_millis().min(u128::from(u64::MAX)) as u64,
			Ordering::Relaxed,
		);
		if age > MAX_BACKLOG_AGE {
			counters.stale.fetch_add(1, Ordering::Relaxed);
			decoders.remove(&frame.user);
			decoder_counts(&decoders, &counters);
			mark_broken(frame.user, &mut broken, &lost);
			continue;
		}
		if frame.keyframe {
			broken.retain(|user| *user != frame.user);
		} else if broken.contains(&frame.user) {
			continue;
		}
		if !decoders.contains_key(&frame.user) {
			if decoders.len() >= MAX_DECODERS {
				continue;
			}
			let Some(decoder) = Backend::new(
				prefer_hardware && !software_only.contains(&frame.user),
				frame.user,
				&sink,
				&counters,
				&lifetime,
			) else {
				counters.errors.fetch_add(1, Ordering::Relaxed);
				continue;
			};
			decoders.insert(frame.user, decoder);
		}
		let decoder = decoders.get_mut(&frame.user).expect("decoder inserted");
		let hardware = !matches!(decoder, Backend::Software(_));
		let decoded = match decoder.decode(&frame.data, &mut scratch) {
			Ok(Some(picture)) => picture,
			Ok(None) => {
				decoder_counts(&decoders, &counters);
				continue;
			}
			Err(DecodeError::Busy) => {
				// Backpressure, not a decoder fault: keep the decoder and its hardware path,
				// and skip predictions until the requested keyframe arrives.
				counters.stale.fetch_add(1, Ordering::Relaxed);
				decoder_counts(&decoders, &counters);
				mark_broken(frame.user, &mut broken, &lost);
				continue;
			}
			Err(DecodeError::Failed) => {
				// Corrupt or lost data: a fresh decoder waits for the next keyframe. A
				// hardware decoder that fails on a keyframe is replaced by software.
				counters.errors.fetch_add(1, Ordering::Relaxed);
				decoders.remove(&frame.user);
				decoder_counts(&decoders, &counters);
				if hardware && frame.keyframe && !software_only.contains(&frame.user) {
					software_only.push(frame.user);
				}
				mark_broken(frame.user, &mut broken, &lost);
				continue;
			}
		};
		decoder_counts(&decoders, &counters);
		let (width, height) = decoded;
		if !lifetime.load(Ordering::Acquire) {
			continue;
		}
		// Catching up: a late picture with a newer one of its source queued is not shown.
		if age > MAX_DECODE_AGE
			&& let Ok(message) = receive.try_recv()
		{
			let newer = matches!(&message, Decode::Frame(queued, ..) if queued.user == frame.user);
			next = Some(message);
			if newer {
				counters.stale.fetch_add(1, Ordering::Relaxed);
				continue;
			}
		}
		counters.pictures.fetch_add(1, Ordering::Relaxed);
		sink(RemoteFrame {
			user: frame.user,
			picture: platform::video::Picture {
				width,
				height,
				layout: platform::video::Layout::I420,
				color: platform::video::Color::WEBRTC,
				rotation: 0,
				data: &scratch,
			},
		});
	}
	// Hardware pictures still in flight must land before the sink goes away.
	for decoder in decoders.values() {
		if let Backend::Hardware(decoder) = decoder {
			decoder.flush();
		}
	}
}

fn decoder_counts(decoders: &HashMap<u64, Backend>, counters: &DecoderCounters) {
	let hardware = decoders
		.values()
		.filter(|decoder| matches!(decoder, Backend::Hardware(_)))
		.count();
	counters.hardware.store(hardware as u64, Ordering::Relaxed);
	counters
		.software
		.store((decoders.len() - hardware) as u64, Ordering::Relaxed);
}

fn bounded(width: usize, height: usize) -> Result<(u32, u32), ()> {
	let (w, h) = (
		u32::try_from(width).map_err(|_| ())?,
		u32::try_from(height).map_err(|_| ())?,
	);
	if w == 0
		|| h == 0
		|| w > MAX_WIDTH
		|| h > MAX_WIDTH
		|| u64::from(w) * u64::from(h) > MAX_PIXELS
	{
		return Err(());
	}
	Ok((w, h))
}

#[cfg(test)]
mod tests {
	use super::*;

	fn decoder_cleanup_queue(capacity: usize) -> (DecoderQueue, Receiver<Decode>) {
		let (send, receive) = sync_channel(capacity);
		(
			DecoderQueue {
				send,
				worker: None,
				bytes: Arc::new(tokio::sync::Semaphore::new(QUEUE_BYTES)),
				active: Mutex::new(HashMap::new()),
				counters: Arc::default(),
			},
			receive,
		)
	}

	fn decoder_cleanup_keyframe(width: usize, height: usize) -> Vec<u8> {
		use openh264::{
			OpenH264API,
			encoder::{Encoder, EncoderConfig},
			formats::YUVBuffer,
		};
		let mut encoder =
			Encoder::with_api_config(OpenH264API::from_source(), EncoderConfig::new()).unwrap();
		let mut data = Vec::new();
		encoder
			.encode(&YUVBuffer::new(width, height))
			.unwrap()
			.write_vec(&mut data);
		data
	}

	fn decoder_cleanup_sync(queue: &DecoderQueue) -> usize {
		let (send, receive) = sync_channel(1);
		assert!(queue.send.send(Decode::Barrier(send)).is_ok());
		receive.recv_timeout(Duration::from_secs(10)).unwrap()
	}

	/// Decodes one keyframe, resending it when a loaded runner held it past `MAX_BACKLOG_AGE`.
	fn decoder_cleanup_decode(queue: &DecoderQueue, user: u64, data: &[u8]) {
		let deadline = Instant::now() + Duration::from_secs(10);
		loop {
			let stale = queue.counters.stale.load(Ordering::Relaxed);
			assert!(
				offer(
					queue,
					Encoded {
						user,
						data: data.to_vec(),
						keyframe: true
					}
				)
				.unwrap()
			);
			decoder_cleanup_sync(queue);
			if queue.counters.stale.load(Ordering::Relaxed) == stale {
				return;
			}
			assert!(Instant::now() < deadline, "keyframe stayed stale");
		}
	}

	/// Runs the software decoder over keyframes queued `ages` milliseconds ago and returns
	/// the pictures shown, the late count and the users asked for a keyframe.
	fn decode_backlog(ages: &[u64]) -> (u64, u64, Vec<u64>) {
		let data = decoder_cleanup_keyframe(32, 32);
		let (queue, receive) = decoder_cleanup_queue(ages.len());
		let lifetime = Arc::new(AtomicBool::new(true));
		let now = Instant::now();
		for age in ages {
			let permit = queue
				.bytes
				.clone()
				.try_acquire_many_owned(data.len() as u32)
				.unwrap();
			let frame = Encoded {
				user: 7,
				data: data.clone(),
				keyframe: true,
			};
			let queued = now - Duration::from_millis(*age);
			assert!(
				queue
					.send
					.try_send(Decode::Frame(frame, permit, queued, lifetime.clone()))
					.is_ok()
			);
		}
		drop(queue);
		let shown = Arc::new(AtomicU64::new(0));
		let count = shown.clone();
		let sink: VideoSink = Arc::new(move |_| {
			count.fetch_add(1, Ordering::Relaxed);
		});
		let lost: Lost = Arc::default();
		let counters = Arc::new(DecoderCounters::default());
		decode_loop(receive, sink, lost.clone(), counters.clone(), false);
		let lost = lost.lock().unwrap().clone();
		(
			shown.load(Ordering::Relaxed),
			counters.stale.load(Ordering::Relaxed),
			lost,
		)
	}

	#[test]
	fn a_late_backlog_is_decoded_and_only_its_newest_picture_shown() {
		// The decoder catches up instead of throwing its references away, so no viewer
		// makes the sender send everyone a keyframe for a moment of local slowness.
		assert_eq!(decode_backlog(&[300, 250, 200]), (1, 2, vec![]));
		assert_eq!(decode_backlog(&[100, 50]), (2, 0, vec![]));
		// A backlog too old to replay is dropped and refreshed by a keyframe as before.
		assert_eq!(decode_backlog(&[600]), (0, 1, vec![7]));
	}

	#[test]
	fn decoder_cleanup_invalidates_full_queue_and_allows_restart() {
		let data = decoder_cleanup_keyframe(32, 32);
		for full in [true, false] {
			let (queue, receive) = decoder_cleanup_queue(3);
			for _ in 0..if full { 3 } else { 1 } {
				assert!(
					offer(
						&queue,
						Encoded {
							user: 7,
							data: data.clone(),
							keyframe: true
						}
					)
					.unwrap()
				);
			}
			remove(&queue, 7);
			if !full {
				assert!(
					offer(
						&queue,
						Encoded {
							user: 7,
							data: data.clone(),
							keyframe: true
						}
					)
					.unwrap()
				);
			}
			let bytes = queue.bytes.clone();
			let counters = queue.counters.clone();
			drop(queue);
			let seen = Arc::new(Mutex::new(Vec::new()));
			let pictures = seen.clone();
			decode_loop(
				receive,
				Arc::new(move |frame| pictures.lock().unwrap().push(frame.user)),
				Arc::default(),
				counters.clone(),
				false,
			);
			assert_eq!(*seen.lock().unwrap(), if full { vec![] } else { vec![7] });
			assert_eq!(counters.errors.load(Ordering::Relaxed), 0);
			assert_eq!(counters.software.load(Ordering::Relaxed), u64::from(!full));
			assert_eq!(bytes.available_permits(), QUEUE_BYTES);
		}
	}

	#[test]
	fn decoder_cleanup_full_queue_rapid_off_on_keeps_only_the_new_lifetime() {
		let data = decoder_cleanup_keyframe(32, 32);
		let (queue, receive) = decoder_cleanup_queue(3);
		let (seen, pictures) = sync_channel(8);
		let (resume, paused) = sync_channel(1);
		let paused = Mutex::new(paused);
		let counters = queue.counters.clone();
		let worker = std::thread::spawn(move || {
			decode_loop(
				receive,
				Arc::new(move |frame| {
					seen.send(frame.user).unwrap();
					if frame.user == 1 {
						paused
							.lock()
							.unwrap()
							.recv_timeout(Duration::from_secs(10))
							.unwrap();
					}
				}),
				Arc::default(),
				counters,
				false,
			)
		});
		assert!(
			offer(
				&queue,
				Encoded {
					user: 1,
					data: data.clone(),
					keyframe: true
				}
			)
			.unwrap()
		);
		assert_eq!(pictures.recv_timeout(Duration::from_secs(10)).unwrap(), 1);
		// The first sink is paused, so all three old frames and the failed wake are deterministic.
		for _ in 0..3 {
			assert!(
				offer(
					&queue,
					Encoded {
						user: 7,
						data: data.clone(),
						keyframe: true
					}
				)
				.unwrap()
			);
		}
		remove(&queue, 7);
		// Restart before the old queue drains; the first offer creates a fresh lifetime.
		assert!(
			!offer(
				&queue,
				Encoded {
					user: 7,
					data: data.clone(),
					keyframe: true
				}
			)
			.unwrap()
		);
		resume.send(()).unwrap();
		let deadline = Instant::now() + Duration::from_secs(10);
		while !offer(
			&queue,
			Encoded {
				user: 7,
				data: data.clone(),
				keyframe: true,
			},
		)
		.unwrap()
		{
			assert!(Instant::now() < deadline, "decoder did not drain its queue");
			std::thread::yield_now();
		}
		decoder_cleanup_sync(&queue);
		assert_eq!(pictures.try_iter().collect::<Vec<_>>(), vec![7]);
		assert_eq!(queue.counters.software.load(Ordering::Relaxed), 2);
		drop(queue);
		worker.join().unwrap();
	}

	#[test]
	fn decoder_cleanup_tracks_all_sources_and_reassigned_owners() {
		let (queue, receive) = decoder_cleanup_queue(16);
		let mut receivers = Receivers::default();
		receivers.announce(7, 700).unwrap();
		receivers.announce(7, 710).unwrap();
		assert!(
			offer(
				&queue,
				Encoded {
					user: 7,
					data: vec![0],
					keyframe: true
				}
			)
			.unwrap()
		);
		let original = queue.active.lock().unwrap()[&7].clone();
		assert!(matches!(receive.try_recv(), Ok(Decode::Frame(..))));
		retain_sources(&queue, &receivers);
		assert!(matches!(
			receive.try_recv(),
			Err(std::sync::mpsc::TryRecvError::Empty)
		));
		// Reassigning one of a user's sources must not cancel their remaining source.
		receivers.announce(8, 700).unwrap();
		retain_sources(&queue, &receivers);
		assert!(original.load(Ordering::Acquire));
		assert!(matches!(
			receive.try_recv(),
			Err(std::sync::mpsc::TryRecvError::Empty)
		));
		// Reassigning the final SSRC must also release its previous owner's decoder.
		receivers.announce(8, 710).unwrap();
		retain_sources(&queue, &receivers);
		assert!(!original.load(Ordering::Acquire));
		assert!(!queue.active.lock().unwrap().contains_key(&7));
		assert!(matches!(receive.try_recv(), Ok(Decode::Wake)));
		assert!(
			offer(
				&queue,
				Encoded {
					user: 8,
					data: vec![0],
					keyframe: true
				}
			)
			.unwrap()
		);
		let current = queue.active.lock().unwrap()[&8].clone();
		receivers.announce(8, 0).unwrap();
		retain_sources(&queue, &receivers);
		assert!(!current.load(Ordering::Acquire));
	}

	#[test]
	fn decoder_cleanup_releases_slots_for_another_participant() {
		let data = decoder_cleanup_keyframe(32, 32);
		let (queue, receive) = decoder_cleanup_queue(16);
		let counters = queue.counters.clone();
		let seen = Arc::new(Mutex::new(Vec::new()));
		let pictures = seen.clone();
		let worker = std::thread::spawn(move || {
			decode_loop(
				receive,
				Arc::new(move |frame| pictures.lock().unwrap().push(frame.user)),
				Arc::default(),
				counters,
				false,
			)
		});
		let mut receivers = Receivers::default();
		for user in 1..=MAX_DECODERS as u64 {
			crate::transport::announce_video(
				&mut receivers,
				&queue,
				user,
				&serde_json::json!({"video_ssrc": user}),
			)
			.unwrap();
			decoder_cleanup_decode(&queue, user, &data);
		}
		assert_eq!(
			queue.counters.software.load(Ordering::Relaxed),
			MAX_DECODERS as u64
		);
		crate::transport::announce_video(
			&mut receivers,
			&queue,
			1,
			&serde_json::json!({"video_ssrc": 0, "streams": [{"type": "video", "ssrc": 1}]}),
		)
		.unwrap();
		decoder_cleanup_sync(&queue);
		assert_eq!(
			queue.counters.software.load(Ordering::Relaxed),
			MAX_DECODERS as u64
		);
		crate::transport::announce_video(
			&mut receivers,
			&queue,
			1,
			&serde_json::json!({"video_ssrc": 0, "streams": []}),
		)
		.unwrap();
		decoder_cleanup_sync(&queue);
		assert_eq!(
			queue.counters.software.load(Ordering::Relaxed),
			MAX_DECODERS as u64 - 1
		);
		crate::transport::announce_video(
			&mut receivers,
			&queue,
			9,
			&serde_json::json!({"video_ssrc": 9}),
		)
		.unwrap();
		decoder_cleanup_decode(&queue, 9, &data);
		assert_eq!(seen.lock().unwrap().last(), Some(&9));
		assert_eq!(
			queue.counters.software.load(Ordering::Relaxed),
			MAX_DECODERS as u64
		);
		assert!(decoder_cleanup_sync(&queue) > 0);
		for user in 2..=9 {
			crate::transport::announce_video(
				&mut receivers,
				&queue,
				user,
				&serde_json::json!({"video_ssrc": 0, "streams": []}),
			)
			.unwrap();
		}
		assert_eq!(
			decoder_cleanup_sync(&queue),
			0,
			"final camera-off releases scratch"
		);
		assert_eq!(queue.counters.software.load(Ordering::Relaxed), 0);
		drop(queue);
		worker.join().unwrap();
	}

	#[test]
	fn parameter_set_detection_needs_both_sps_and_pps() {
		assert!(has_parameter_sets(&[
			0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 3
		]));
		assert!(!has_parameter_sets(&[
			0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x65, 3
		]));
		assert!(!has_parameter_sets(&[0, 0, 0, 1, 0x65, 3]));
		assert!(!has_parameter_sets(&[]));
	}

	#[test]
	fn single_stap_and_fragmented_nal_units_rebuild_annex_b() {
		let mut assembler = Assembler::default();
		// SPS + PPS aggregated, then a fragmented IDR slice, all in one picture.
		let stap = [24, 0, 2, 0x67, 0xaa, 0, 1, 0x68];
		assert!(assembler.push(10, 900, false, &stap).is_none());
		let start = [0x7c, 0x85, 1, 2, 3];
		let middle = [0x7c, 0x05, 4, 5];
		let end = [0x7c, 0x45, 6];
		assert!(assembler.push(11, 900, false, &start).is_none());
		assert!(assembler.push(12, 900, false, &middle).is_none());
		let frame = assembler.push(13, 900, true, &end).unwrap();
		assert_eq!(
			frame,
			vec![
				0, 0, 0, 1, 0x67, 0xaa, 0, 0, 0, 1, 0x68, 0, 0, 0, 1, 0x65, 1, 2, 3, 4, 5, 6
			]
		);
		// A single NAL picture after a lost packet is dropped, the next intact one is kept.
		assert!(assembler.push(15, 1800, true, &[0x41, 9]).is_none());
		assert_eq!(
			assembler.push(16, 2700, true, &[0x41, 9]).unwrap(),
			vec![0, 0, 0, 1, 0x41, 9]
		);
		// Unknown NAL types and oversized frames never complete.
		assert!(assembler.push(17, 3600, true, &[29, 1]).is_none());
		let mut huge = Assembler::default();
		let chunk = vec![7u8; 1200];
		let mut sequence = 0u16;
		for _ in 0..(MAX_FRAME_BYTES / 1200 + 2) {
			assert!(huge.push(sequence, 1, false, &chunk).is_none());
			sequence = sequence.wrapping_add(1);
		}
		assert!(huge.push(sequence, 1, true, &chunk).is_none());
	}
	#[test]
	fn packet_loss_requests_a_keyframe_before_accepting_predictions() {
		let start = Instant::now();
		for missing_marker in [false, true] {
			let mut receivers = Receivers::default();
			receivers.announce(7, 700).unwrap();
			assert_eq!(
				receivers.push(700, 1, 900, true, &[0x65, 1], start).len(),
				1
			);
			assert!(receivers.accept(7, true));
			assert!(receivers.keyframe_requests().next().is_none());
			let later = start + REPAIR_WAIT;
			let next = if missing_marker { 4 } else { 6 };
			if missing_marker {
				assert!(
					receivers
						.push(700, 2, 1800, false, &[0x41, 1], start)
						.is_empty()
				);
				// A new timestamp exposes an unfinished prior picture even without a sequence gap.
				assert_eq!(
					receivers.push(700, 3, 2700, true, &[0x41, 2], start).len(),
					1
				);
			} else {
				// A gap holds the next picture back while the missing packet can still be resent,
				assert!(receivers.push(700, 2, 1800, true, &[0x41, 1], start).len() == 1);
				assert!(
					receivers
						.push(700, 4, 2700, true, &[0x41, 2], start)
						.is_empty()
				);
				assert!(receivers.keyframe_requests().next().is_none());
				// then drops the broken picture and asks for a keyframe once that wait is over.
				assert_eq!(
					receivers.push(700, 5, 3600, true, &[0x41, 2], later).len(),
					1
				);
			}
			assert_eq!(receivers.keyframe_requests().collect::<Vec<_>>(), vec![700]);
			assert!(!receivers.accept(7, false));
			assert_eq!(
				receivers
					.push(700, next, 4500, true, &[0x41, 3], later)
					.len(),
				1
			);
			assert!(!receivers.accept(7, false));
			assert_eq!(
				receivers
					.push(700, next + 1, 5400, true, &[0x65, 4], later)
					.len(),
				1
			);
			assert!(receivers.accept(7, true));
			assert!(receivers.keyframe_requests().next().is_none());
			assert!(receivers.accept(7, false));
		}

		{
			let mut receivers = Receivers::default();
			receivers.announce(7, 700).unwrap();
			assert!(
				receivers
					.push(999, 1, 900, true, &[0x65, 1], start)
					.is_empty()
			);
			assert_eq!(
				receivers.push(700, 1, 900, true, &[0x65, 1], start).len(),
				1
			);
			assert!(
				receivers
					.push(700, 3, 1800, true, &[0x41, 1], start)
					.is_empty()
			);
			assert!(
				receivers
					.push(700, 4, 2700, true, &[0x41, 1], start + REPAIR_WAIT)
					.len() == 1
			);
			let stats = receivers.take_stats();
			assert_eq!(
				(stats.unknown_ssrc, stats.incomplete, stats.complete),
				(1, 1, 2)
			);
			assert_eq!((stats.lost, stats.repaired, stats.unrepaired), (1, 0, 1));
			assert!(receivers.awaiting());
			let stats = receivers.take_stats();
			assert_eq!(
				(stats.unknown_ssrc, stats.incomplete, stats.complete),
				(0, 0, 0)
			);
		}
	}
	#[test]
	fn a_lost_packet_is_asked_for_again_and_its_retransmission_completes_the_pictures() {
		let start = Instant::now();
		let mut receivers = Receivers::default();
		receivers.announce(7, 700).unwrap();
		assert_eq!(
			receivers
				.push(700, 65534, 900, true, &[0x65, 1], start)
				.len(),
			1
		);
		assert!(receivers.accept(7, true));
		// The first half of the next picture (65535, across the wrap) is lost; its second half
		// and the picture after it arrive and wait.
		let (first_half, second_half) = ([0x7c, 0x81, 1], [0x7c, 0x41, 2]);
		assert!(
			receivers
				.push(700, 0, 1800, true, &second_half, start)
				.is_empty()
		);
		assert!(
			receivers
				.push(700, 1, 2700, true, &[0x41, 3], start)
				.is_empty()
		);
		// Asked for at once, and again only after a while.
		let asked = start;
		assert_eq!(receivers.nacks(asked), vec![(700, vec![65535])]);
		assert!(receivers.nacks(asked).is_empty());
		assert_eq!(
			receivers.nacks(asked + NACK_RETRY),
			vec![(700, vec![65535])]
		);
		// The retransmission releases both pictures in order, and no keyframe is needed.
		let frames = receivers.push(700, 65535, 1800, false, &first_half, asked + NACK_RETRY);
		assert_eq!(
			frames,
			vec![
				(7, vec![0, 0, 0, 1, 0x61, 1, 2]),
				(7, vec![0, 0, 0, 1, 0x41, 3])
			]
		);
		assert!(receivers.accept(7, false));
		assert!(receivers.keyframe_requests().next().is_none());
		// A late duplicate of a delivered packet changes nothing.
		assert!(
			receivers
				.push(700, 65535, 1800, false, &first_half, asked + NACK_RETRY)
				.is_empty()
		);
		let stats = receivers.take_stats();
		assert_eq!((stats.lost, stats.repaired, stats.unrepaired), (1, 1, 0));
		// Padding-only packets fill the sequence without breaking the next picture.
		assert!(receivers.push(700, 2, 2700, false, &[], asked).is_empty());
		assert_eq!(
			receivers.push(700, 3, 3600, true, &[0x41, 4], asked).len(),
			1
		);
		assert!(receivers.keyframe_requests().next().is_none());
		// A jump no repair could bridge gives up at once instead of holding a second of video.
		assert!(
			receivers
				.push(700, 3 + 2000, 4500, true, &[0x65, 5], asked)
				.is_empty()
		);
		assert_eq!(receivers.keyframe_requests().collect::<Vec<_>>(), vec![700]);
		assert!(receivers.nacks(asked + NACK_RETRY * 2).is_empty());
		assert_eq!(
			receivers
				.push(700, 3 + 2001, 5400, true, &[0x65, 6], asked)
				.len(),
			1
		);
	}
	#[test]
	fn nacks_pack_sixteen_packets_per_entry_and_parse_back() {
		let (header, body) = nack(9, 42, &[65535, 0, 1, 20, 40]);
		assert_eq!(header, [0x81, 205, 0, 5, 0, 0, 0, 9]);
		assert_eq!(
			body,
			[0, 0, 0, 42, 0xff, 0xff, 0, 3, 0, 20, 0, 0, 0, 40, 0, 0]
		);
		let mut crypto = crate::crypto::Encryption::new(&[7; 32]);
		let packet = crypto.seal_rtcp(&header, &body).unwrap();
		assert_eq!(
			crypto.feedback(&packet, 42).unwrap().nacks,
			[65535, 0, 1, 20, 40]
		);
	}
	/// A viewer of one minute of 1080p60 video through random loss and a 60 ms round trip.
	/// Returns pictures shown, the longest freeze and the time spent frozen (gaps over
	/// 150 ms, longer than a retransmission round trip), in milliseconds. Without `repair` it runs the depacketizer alone, as
	/// Leech did before NACKs: every loss waits for a keyframe.
	fn watch_through_loss(loss: f64, repair: bool) -> (usize, u64, u64) {
		use std::{cmp::Reverse, collections::BinaryHeap};
		const FRAMES: u32 = 3600;
		let (frame, rtt) = (Duration::from_micros(16_667), Duration::from_millis(60));
		let start = Instant::now();
		let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
		let mut lost = move || {
			seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
			((seed >> 11) as f64) < loss * (1u64 << 53) as f64
		};
		// Arrivals by time: (at, sequence, timestamp, marker, payload).
		let mut arrivals = BinaryHeap::new();
		let mut sent: HashMap<u16, (u32, bool, Vec<u8>)> = HashMap::new();
		let (mut receivers, mut assembler) = (Receivers::default(), Assembler::default());
		receivers.announce(7, 700).unwrap();
		let (mut awaiting, mut keyframe_due, mut next_pli) = (true, Duration::ZERO, Duration::ZERO);
		let (mut sequence, mut shown, mut last_shown) = (0u16, 0, Duration::ZERO);
		let (mut longest, mut frozen) = (Duration::ZERO, Duration::ZERO);
		let mut tick = Duration::ZERO;
		for index in 0..FRAMES {
			let at = frame * index;
			// The sender answers a keyframe request half a round trip after it was sent.
			let key = index == 0 || (keyframe_due != Duration::ZERO && at >= keyframe_due);
			if key {
				keyframe_due = Duration::ZERO;
			}
			let (packets, kind) = if key { (60, 5) } else { (15, 1) };
			for part in 0..packets {
				let header = match part {
					0 => 0x80 | kind,
					part if part == packets - 1 => 0x40 | kind,
					_ => kind,
				};
				let payload = vec![0x7c, header, index as u8];
				let marker = part == packets - 1;
				sent.insert(sequence, (index * 1500, marker, payload.clone()));
				if !lost() {
					arrivals.push(Reverse((
						at + rtt / 2,
						sequence,
						index * 1500,
						marker,
						payload,
					)));
				}
				sequence = sequence.wrapping_add(1);
			}
			// Deliver everything that arrived before the next picture, with 20 ms ticks.
			let until = at + frame;
			loop {
				let next_arrival = arrivals.peek().map(|Reverse(arrival)| arrival.0);
				let next_tick = tick + Duration::from_millis(20);
				if next_arrival.is_some_and(|arrival| arrival <= next_tick.min(until)) {
					let Reverse((now, sequence, timestamp, marker, payload)) =
						arrivals.pop().unwrap();
					let frames = if repair {
						receivers.push(700, sequence, timestamp, marker, &payload, start + now)
					} else {
						let frame = assembler.push(sequence, timestamp, marker, &payload);
						if std::mem::take(&mut assembler.lost) {
							awaiting = true;
						}
						frame.map(|frame| (7, frame)).into_iter().collect()
					};
					if repair {
						for (_, missing) in receivers.nacks(start + now) {
							for sequence in missing {
								let (timestamp, marker, payload) = sent[&sequence].clone();
								if !lost() {
									arrivals.push(Reverse((
										now + rtt,
										sequence,
										timestamp,
										marker,
										payload,
									)));
								}
							}
						}
					}
					for (_, data) in frames {
						let keyframe = is_keyframe(&data);
						let accepted = if repair {
							receivers.accept(7, keyframe)
						} else {
							awaiting &= !keyframe;
							!awaiting
						};
						if accepted {
							let gap = now - last_shown;
							longest = longest.max(gap);
							if gap > Duration::from_millis(150) {
								frozen += gap;
							}
							(shown, last_shown) = (shown + 1, now);
						}
					}
				} else if next_tick <= until {
					tick = next_tick;
					if repair {
						for (_, missing) in receivers.nacks(start + tick) {
							for sequence in missing {
								let (timestamp, marker, payload) = sent[&sequence].clone();
								if !lost() {
									arrivals.push(Reverse((
										tick + rtt,
										sequence,
										timestamp,
										marker,
										payload,
									)));
								}
							}
						}
						awaiting = receivers.awaiting();
					}
					if awaiting && tick >= next_pli {
						next_pli = tick + Duration::from_millis(500);
						if keyframe_due == Duration::ZERO {
							keyframe_due = tick + rtt / 2;
						}
					}
				} else {
					break;
				}
			}
		}
		let ms = |duration: Duration| duration.as_millis() as u64;
		(shown, ms(longest), ms(frozen))
	}

	/// `cargo test -p discord-voice compare_loss_recovery -- --ignored --nocapture`
	#[test]
	#[ignore]
	fn compare_loss_recovery() {
		for loss in [0.001, 0.005, 0.01, 0.03] {
			for repair in [false, true] {
				let (shown, longest, frozen) = watch_through_loss(loss, repair);
				eprintln!(
					"{:.1}% loss, {}: {shown} of 3600 pictures shown, longest freeze {longest} ms, \
					 {:.1} s frozen per minute",
					loss * 100.0,
					if repair {
						"NACK repair"
					} else {
						"keyframes only"
					},
					frozen as f64 / 1000.0,
				);
			}
		}
	}

	#[test]
	fn repair_keeps_a_lossy_stream_moving() {
		let (shown, longest, frozen) = watch_through_loss(0.01, true);
		assert!(shown > 3500, "{shown} pictures shown");
		assert!(
			longest < 300 && frozen < 1000,
			"longest {longest} ms, frozen {frozen} ms"
		);
	}

	#[test]
	fn receivers_bind_ssrcs_to_users_within_the_source_limit() {
		let mut receivers = Receivers::default();
		receivers.announce(5, 100).unwrap();
		receivers.announce(5, 101).unwrap();
		let now = Instant::now();
		assert_eq!(
			receivers.push(100, 1, 1, true, &[0x41, 1], now),
			vec![(5, vec![0, 0, 0, 1, 0x41, 1])]
		);
		assert!(receivers.push(999, 1, 1, true, &[0x41, 1], now).is_empty());
		receivers.announce(5, 0).unwrap();
		assert!(receivers.push(100, 2, 2, true, &[0x41, 1], now).is_empty());
		for ssrc in 1..=MAX_SOURCES as u32 {
			receivers.announce(u64::from(ssrc), ssrc).unwrap();
		}
		assert!(receivers.announce(99, 4242).is_err());
		// Predictions are gated until the first keyframe, and again after a drop.
		let mut gated = Receivers::default();
		gated.announce(7, 700).unwrap();
		assert!(!gated.accept(7, false));
		assert!(gated.accept(7, true));
		assert!(gated.accept(7, false));
		gated.require_keyframe(7);
		assert!(!gated.accept(7, false));
		assert!(is_keyframe(&[0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x65, 2]));
		assert!(!is_keyframe(&[0, 0, 0, 1, 0x41, 9]));
		assert!(bounded(3840, 2160).is_ok());
		assert!(bounded(2160, 3840).is_ok());
		assert!(bounded(3840, 2161).is_err());
		assert!(bounded(3841, 1080).is_err());
		assert!(bounded(0, 4).is_err());
	}
	#[test]
	fn software_decoders_reuse_scratch_across_alternating_resolutions() {
		use openh264::{
			OpenH264API,
			encoder::{Encoder, EncoderConfig},
			formats::YUVBuffer,
		};
		let mut streams: Vec<_> = [(64, 64), (32, 32)]
			.into_iter()
			.map(|(width, height)| {
				let mut encoder =
					Encoder::with_api_config(OpenH264API::from_source(), EncoderConfig::new())
						.unwrap();
				let mut data = Vec::new();
				encoder
					.encode(&YUVBuffer::new(width, height))
					.unwrap()
					.write_vec(&mut data);
				let decoder = Backend::Software(openh264::decoder::Decoder::new().unwrap());
				(decoder, data, (width as u32, height as u32))
			})
			.collect();
		// Growing from the smaller picture still holds the whole larger one. `reserve_exact`
		// only promises a lower bound, so the exact capacity is left to the allocator.
		let mut grown = Vec::new();
		for index in [1, 0] {
			let (decoder, data, _) = &mut streams[index];
			assert!(decoder.decode(data, &mut grown).is_ok());
		}
		let bytes = platform::video::Layout::I420.len(64, 64).unwrap();
		assert!(grown.capacity() >= bytes);
		let mut scratch = Vec::new();
		let mut allocation = None;
		for _ in 0..4 {
			for (decoder, data, dimensions) in &mut streams {
				assert_eq!(decoder.decode(data, &mut scratch), Ok(Some(*dimensions)));
				// Exactly one packed I420 picture; the larger allocation is kept.
				let bytes = platform::video::Layout::I420
					.len(dimensions.0, dimensions.1)
					.unwrap();
				assert_eq!(scratch.len(), bytes);
				let current = (scratch.as_ptr(), scratch.capacity());
				assert_eq!(*allocation.get_or_insert(current), current);
			}
		}
	}

	/// `cargo test --release -p discord-voice compare_alternating_software_decode -- --ignored --nocapture`
	#[test]
	#[ignore]
	fn compare_alternating_software_decode() {
		use openh264::{
			OpenH264API,
			encoder::{Encoder, EncoderConfig},
			formats::YUVBuffer,
		};
		let streams: Vec<_> = [(1920, 1080), (1280, 720)]
			.into_iter()
			.map(|(width, height)| {
				let mut encoder =
					Encoder::with_api_config(OpenH264API::from_source(), EncoderConfig::new())
						.unwrap();
				let mut data = Vec::new();
				encoder
					.encode(&YUVBuffer::new(width, height))
					.unwrap()
					.write_vec(&mut data);
				data
			})
			.collect();
		for run in 0..6 {
			let mut decoders = streams
				.iter()
				.map(|_| Backend::Software(openh264::decoder::Decoder::new().unwrap()))
				.collect::<Vec<_>>();
			let mut scratch = Vec::new();
			let mut length_changes = 0;
			let mut peak_capacity = 0;
			let start = std::time::Instant::now();
			for _ in 0..60 {
				for (decoder, data) in decoders.iter_mut().zip(&streams) {
					let previous = scratch.len();
					let (width, height) = decoder.decode(data, &mut scratch).unwrap().unwrap();
					std::hint::black_box((width, height, &scratch[..]));
					length_changes += usize::from(previous != scratch.len());
					peak_capacity = peak_capacity.max(scratch.capacity());
				}
			}
			println!(
				"alternating software run={run} (0=warmup) frames=120 ms={:.3} scratch_length_changes={length_changes} peak_scratch_capacity={peak_capacity}",
				start.elapsed().as_secs_f64() * 1000.0
			);
		}
	}

	#[cfg(target_os = "macos")]
	#[test]
	fn hardware_decoder_round_trips_an_openh264_keyframe() {
		use openh264::{
			OpenH264API,
			encoder::{Encoder, EncoderConfig},
			formats::YUVBuffer,
		};
		let mut encoder =
			Encoder::with_api_config(OpenH264API::from_source(), EncoderConfig::new()).unwrap();
		let yuv = YUVBuffer::new(320, 240);
		let pictures = Arc::new(std::sync::Mutex::new(Vec::new()));
		let seen = pictures.clone();
		let sink: VideoSink = Arc::new(move |frame: RemoteFrame| {
			seen.lock().unwrap().push((
				frame.user,
				frame.picture.width,
				frame.picture.height,
				frame.picture.to_rgba().unwrap().2,
			));
		});
		let counters = Arc::new(DecoderCounters::default());
		let lifetime = Arc::new(AtomicBool::new(true));
		let mut decoder =
			Backend::new(true, 9, &sink, &counters, &lifetime).expect("hardware backend");
		assert!(matches!(decoder, Backend::Hardware(_)));
		let mut scratch = Vec::new();
		for _ in 0..3 {
			let encoded = encoder.encode(&yuv).unwrap();
			let mut data = Vec::new();
			encoded.write_vec(&mut data);
			assert!(!data.is_empty());
			assert!(decoder.decode(&data, &mut scratch).unwrap().is_none());
		}
		decoder.flush();
		let delivered = {
			let pictures = pictures.lock().unwrap();
			assert!(!pictures.is_empty(), "VideoToolbox produced pictures");
			let frame = &pictures[0];
			assert_eq!((frame.0, frame.1, frame.2), (9, 320, 240));
			assert_eq!(frame.3.len(), 320 * 240 * 4);
			assert!(frame.3.as_chunks::<4>().0.iter().all(|px| px[3] == 255));
			pictures.len() as u64
		};
		assert_eq!(counters.pictures.load(Ordering::Relaxed), delivered);
		lifetime.store(false, Ordering::Release);
		let mut data = Vec::new();
		encoder.encode(&yuv).unwrap().write_vec(&mut data);
		decoder.decode(&data, &mut scratch).unwrap();
		decoder.flush();
		assert_eq!(pictures.lock().unwrap().len() as u64, delivered);
		assert_eq!(
			counters.pictures.load(Ordering::Relaxed),
			delivered,
			"cancelled hardware callbacks must not reset the stall detector"
		);
	}
	/// `cargo test -p discord-voice compare_decoder_backends -- --ignored --nocapture`
	#[cfg(target_os = "macos")]
	#[test]
	#[ignore]
	fn compare_decoder_backends() {
		use openh264::{
			OpenH264API,
			encoder::{BitRate, Encoder, EncoderConfig},
			formats::YUVBuffer,
		};
		let mut encoder = Encoder::with_api_config(
			OpenH264API::from_source(),
			EncoderConfig::new().bitrate(BitRate::from_bps(6_000_000)),
		)
		.unwrap();
		let (width, height) = (1280usize, 720usize);
		let frames: Vec<Vec<u8>> = (0..60u8)
			.map(|i| {
				let mut yuv = vec![0u8; width * height * 3 / 2];
				for (n, byte) in yuv[..width * height].iter_mut().enumerate() {
					*byte = ((n / width) as u8).wrapping_add(i.wrapping_mul(3));
				}
				let mut data = Vec::new();
				encoder
					.encode(&YUVBuffer::from_vec(yuv, width, height))
					.unwrap()
					.write_vec(&mut data);
				data
			})
			.collect();
		for hardware in [true, false] {
			let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
			let seen = count.clone();
			let sink: VideoSink = Arc::new(move |_| {
				seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
			});
			let mut decoder = Backend::new(
				hardware,
				1,
				&sink,
				&Arc::default(),
				&Arc::new(AtomicBool::new(true)),
			)
			.unwrap();
			let mut scratch = Vec::new();
			// Session start-up (IOSurface, Metal) is a one-time cost; time steady state only.
			let _ = decoder.decode(&frames[0], &mut scratch);
			decoder.flush();
			count.store(0, std::sync::atomic::Ordering::Relaxed);
			let start = std::time::Instant::now();
			let mut pictures = 0;
			for frame in &frames[1..] {
				if let Ok(Some(_)) = decoder.decode(frame, &mut scratch) {
					pictures += 1;
				}
			}
			decoder.flush();
			let pictures = pictures + count.load(std::sync::atomic::Ordering::Relaxed);
			println!(
				"{} decoder: {pictures} pictures of 720p in {:?} ({:.2} ms per frame)",
				if hardware { "VideoToolbox" } else { "openh264" },
				start.elapsed(),
				start.elapsed().as_secs_f64() * 1000.0 / pictures.max(1) as f64
			);
		}
	}
	#[test]
	fn decoder_thread_rejects_garbage_and_ends_with_its_sender() {
		let frames = Arc::new(std::sync::Mutex::new(0usize));
		let seen = frames.clone();
		let (sender, lost) = spawn_decoder(Arc::new(move |_| *seen.lock().unwrap() += 1)).unwrap();
		assert!(
			offer(
				&sender,
				Encoded {
					user: 1,
					data: vec![0, 0, 0, 1, 0x65, 1, 2, 3],
					keyframe: true,
				},
			)
			.unwrap()
		);
		drop(sender);
		std::thread::sleep(std::time::Duration::from_millis(50));
		assert_eq!(*frames.lock().unwrap(), 0);
		// Garbage after a keyframe header is a decode failure the transport must learn about.
		let mut receivers = Receivers::default();
		receivers.announce(1, 100).unwrap();
		receivers.accept(1, true);
		receivers.absorb(&lost);
		assert_eq!(
			receivers.keyframe_requests().collect::<Vec<_>>(),
			if lost.lock().unwrap().is_empty() && !receivers.accept(1, false) {
				vec![100]
			} else {
				vec![]
			}
		);
		let (header, body) = pli(7, 100);
		assert_eq!(header, [0x81, 206, 0, 2, 0, 0, 0, 7]);
		assert_eq!(body, 100u32.to_be_bytes());
	}
}
