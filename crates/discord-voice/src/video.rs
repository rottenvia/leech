//! Small Annex-B H.264 packetizer for a single Go Live video stream.
use std::{collections::VecDeque, time::Duration};
use tokio::time::Instant;

const MTU: usize = 1200;
const RTP_HEADER: usize = 12;
// XChaCha20-Poly1305 tag plus the rtpsize nonce trailer.
const TRANSPORT_OVERHEAD: usize = 20;
// Reserve the original sequence number added by RFC 4588 retransmission.
const MAX_PAYLOAD: usize = MTU - RTP_HEADER - TRANSPORT_OVERHEAD - 2;
pub(crate) const MAX_FRAGMENTS: usize = 2048;
const MAX_DAVE_FRAME: usize = 2 * 1024 * 1024 + 64 * 1024;

pub(crate) struct Packet {
	pub header: [u8; RTP_HEADER],
	pub payload: Vec<u8>,
}

/// libwebrtc's default: the pacer drains at 2.5x the encoder target, so an average frame
/// leaves in well under its frame interval while keyframes still avoid a line-rate burst.
const PACING_FACTOR: f64 = 2.5;
/// Longest sleep the pacer accounts for. A coarse OS timer (Windows' 15.6 ms default tick)
/// or a delayed task sends proportionally more on its next wake instead of losing frames.
const MAX_CATCH_UP: Duration = Duration::from_millis(100);
/// Budget a fresh access unit may send before the first pacing sleep.
const INITIAL_BURST: f64 = (4 * MTU) as f64;
/// A scene change is many times an average picture and took up to 300 ms at the target's pace,
/// while the pictures after it were skipped. On a link that never showed a limit it leaves
/// within `RUSH`, at `RUSH_BITRATE` at most.
const RUSH: Duration = Duration::from_millis(25);
const RUSH_BITRATE: f64 = 40_000_000.0;

/// One bounded access unit, paced by elapsed time against the encoder target.
pub(crate) struct Pacer {
	packets: std::vec::IntoIter<Packet>,
	credit: f64,
	repair_credit: f64,
	updated: Instant,
	progress: Instant,
	/// The least this access unit is paced at, in bytes per second.
	rush: f64,
	pub deadline: Instant,
}
impl Pacer {
	pub fn new() -> Self {
		Self {
			packets: Vec::new().into_iter(),
			credit: INITIAL_BURST,
			repair_credit: 0.0,
			updated: Instant::now(),
			progress: Instant::now(),
			rush: 0.0,
			deadline: Instant::now(),
		}
	}
	pub fn is_empty(&self) -> bool {
		self.packets.len() == 0
	}
	pub fn clear(&mut self) {
		self.packets = Vec::new().into_iter();
	}
	pub fn stale(&self, now: Instant) -> bool {
		!self.is_empty() && now.duration_since(self.progress) >= Duration::from_millis(500)
	}
	/// `rush` lets a picture larger than the target's pace allows leave faster.
	pub fn queue(&mut self, packets: Vec<Packet>, now: Instant, rush: bool) {
		let bytes: usize = packets.iter().map(wire_bytes).sum();
		self.rush = if rush {
			(bytes as f64 / RUSH.as_secs_f64()).min(RUSH_BITRATE / 8.0)
		} else {
			0.0
		};
		// Idle time is not banked into a burst; only the small initial allowance carries over.
		self.credit = self.credit.min(INITIAL_BURST);
		self.updated = now;
		self.packets = packets.into_iter();
		self.deadline = now;
		self.progress = now;
	}
	/// Bytes per second the media leaves at.
	fn pace(&self, bitrate: u32) -> f64 {
		(f64::from(bitrate.max(1)) / 8.0 * PACING_FACTOR).max(self.rush)
	}
	fn refill(&mut self, now: Instant, bitrate: u32) {
		let elapsed = now
			.saturating_duration_since(self.updated)
			.min(MAX_CATCH_UP)
			.as_secs_f64();
		self.updated = now;
		let target = f64::from(bitrate) / 8.0;
		let pace = self.pace(bitrate);
		let added = elapsed * pace;
		// Keep a 5 ms bucket on precise timers; a longer wake may spend what it accrued.
		let limit = (pace * 0.005).max(INITIAL_BURST).max(added);
		self.credit = (self.credit + added).min(limit);
		self.repair_credit = (self.repair_credit + elapsed * target * 0.20).min((2 * MTU) as f64);
	}
	pub fn allow_repair(&mut self, now: Instant, bitrate: u32) -> bool {
		self.refill(now, bitrate);
		if self.credit < MTU as f64 || self.repair_credit < MTU as f64 {
			return false;
		}
		self.credit -= MTU as f64;
		self.repair_credit -= MTU as f64;
		true
	}
	pub fn next_batch(&mut self, now: Instant, bitrate: u32) -> impl Iterator<Item = Packet> + '_ {
		self.refill(now, bitrate);
		let mut count = 0;
		let mut shortfall = 0.0;
		for packet in self.packets.as_slice() {
			let bytes = wire_bytes(packet) as f64;
			if bytes > self.credit {
				shortfall = bytes - self.credit;
				break;
			}
			self.credit -= bytes;
			count += 1;
		}
		// Sleep until the next media packet, or else a pending repair, is affordable.
		let (target, pace) = (f64::from(bitrate.max(1)) / 8.0, self.pace(bitrate));
		let wait = if count < self.packets.len() {
			shortfall / pace
		} else {
			((MTU as f64 - self.repair_credit) / (target * 0.20))
				.max((MTU as f64 - self.credit) / pace)
				.max(0.0)
		};
		self.deadline = now + Duration::from_secs_f64(wait.min(0.1)).max(Duration::from_millis(1));
		// A large IDR at a reduced bitrate needs time to drain. Only a lack of
		// progress expires it, otherwise every replacement IDR could be cut off too.
		if count > 0 {
			self.progress = now;
		}
		self.packets.by_ref().take(count)
	}
}

fn wire_bytes(packet: &Packet) -> usize {
	RTP_HEADER + packet.payload.len() + TRANSPORT_OVERHEAD
}

/// First target before any feedback: sharp enough to read text, low enough that a weak
/// uplink does not begin with a second of queued video.
const START_BITRATE: u32 = 2_500_000;
const MIN_BITRATE: u32 = 250_000;
/// How often the target is reconsidered, and how long a cut gets to drain the queue
/// before the next one.
const DECIDE: Duration = Duration::from_millis(250);
const SETTLE: Duration = Duration::from_millis(500);
/// Round-trip time above the path's own minimum, spent in a queue (usually the sender's
/// uplink). Above `QUEUE_HOLD` the target stops growing; above `QUEUE_CUT` it is cut.
const QUEUE_HOLD: Duration = Duration::from_millis(30);
const QUEUE_CUT: Duration = Duration::from_millis(80);

/// Loss that stops growth, and that takes the last growth back when it followed on it.
const LOSS_HOLD: f64 = 0.02;
const LOSS_CUT: f64 = 0.10;
/// Loss that ends growth near a known limit on a link that lost nothing before: one step of a
/// receiver report.
const LOSS_TRY: f64 = 1.0 / 256.0;
/// A REMB unchanged for this long is a constant of the server, not an estimate of anything:
/// Discord's says 4.2 Mbps for whole shares without loss or a queue.
const REMB_STILL: Duration = Duration::from_secs(4);
/// Trouble this soon after the target grew came from that growth.
const AFTER_GROWTH: Duration = Duration::from_secs(5);
/// The wait before a found limit is tried again, doubled each time it still holds.
const RETRY: Duration = Duration::from_secs(10);

/// The rate at which the link last ran out.
#[derive(Clone, Copy)]
struct Knee {
	rate: u32,
	/// How often in a row it was found there.
	hits: u32,
}

/// Sender rate control. Loss that viewers report, imply through NACKs or that the local
/// socket refuses cuts the target within a quarter second, and a round trip growing
/// through the uplink queue cuts it before any loss shows, since a weak uplink buffers
/// seconds of video first. A REMB that moves caps it; one that never does is no estimate.
/// Clean feedback grows it 12% a second until the link shows a limit. From then on it stays
/// just under that limit and tries it again after 10 seconds, then 20, 40 and 80, 2% a second.
/// Light loss or a short queue right after growing takes the growth back; light loss from
/// anywhere else, such as a weak Wi-Fi, only stops it. A still picture that leaves the target
/// unused never grows it, so motion afterwards cannot burst past the uplink.
pub(crate) struct Rate {
	pub target: u32,
	pub maximum: u32,
	/// Queueing that stops growth, and that cuts.
	pub queue: [Duration; 2],
	knee: Option<Knee>,
	at: Instant,
	grown: Instant,
	/// The last growth trouble can still be blamed on, and how often that took some back.
	raised: Option<Instant>,
	taken: u32,
	/// The target grew towards a known limit while nothing was lost.
	trying: bool,
	cut: Option<Instant>,
	heard: Option<Instant>,
	loss: Option<u8>,
	sent: u32,
	lost: u32,
	/// Loss counted here, smoothed over about two decisions: one lost pair is not a rate.
	light: f64,
	limit: Option<(u32, Instant)>,
	estimate: Option<u32>,
	/// The last REMB and since when it says the same.
	remb: Option<(u32, Instant)>,
	trip: RoundTrip,
}
impl Rate {
	pub fn new(maximum: u32, now: Instant) -> Self {
		Self {
			target: START_BITRATE.min(maximum),
			maximum,
			queue: [QUEUE_HOLD, QUEUE_CUT],
			knee: None,
			at: now,
			grown: now,
			raised: None,
			taken: 0,
			trying: false,
			cut: None,
			heard: None,
			loss: None,
			sent: 0,
			lost: 0,
			light: 0.0,
			limit: None,
			estimate: None,
			remb: None,
			trip: RoundTrip::default(),
		}
	}
	/// A receiver report's fraction lost (/256) and a REMB estimate.
	pub fn observe(&mut self, loss: Option<u8>, estimate: Option<u32>, now: Instant) {
		if let Some(loss) = loss {
			self.loss = Some(self.loss.map_or(loss, |old| old.max(loss)));
			self.heard = Some(now);
		}
		if let Some(estimate) = estimate {
			self.heard = Some(now);
			let before = self.remb;
			let still = before.filter(|(held, _)| held.abs_diff(estimate) <= held / 50);
			self.remb = still.or(Some((estimate, now)));
			if still.is_some_and(|(_, since)| now.duration_since(since) >= REMB_STILL) {
				(self.estimate, self.limit) = (None, None);
				return;
			}
			// REMB describes the wire rate; leave room for RTP/AEAD and bounded repairs.
			let mut limit = (u64::from(estimate) * 4 / 5) as u32;
			// An estimate on its way up stops growth; it is no reason to send less.
			if before.is_some_and(|(held, _)| estimate >= held) {
				limit = limit.max(self.target);
			}
			self.estimate = Some(self.estimate.map_or(limit, |old| old.min(limit)));
		}
	}
	/// Media packets handed to the socket, and how many it refused.
	pub fn sent(&mut self, packets: u32, refused: u32) {
		self.sent = self.sent.saturating_add(packets);
		self.lost = self.lost.saturating_add(refused);
	}
	/// Packets a receiver asked for again for the first time.
	pub fn nacked(&mut self, packets: u32) {
		self.lost = self.lost.saturating_add(packets);
	}
	pub fn round_trip(&mut self, sample: Duration, now: Instant) {
		self.trip.add(sample, now);
		self.heard = Some(now);
	}
	/// The latest round trip and how much of it was queueing, for the stream log.
	pub fn delay(&self, now: Instant) -> Option<(Duration, Duration)> {
		Some((self.trip.latest(now)?, self.trip.queued(now)?))
	}
	/// The link never ran out so far: a large picture may leave at once.
	pub fn unlimited(&self) -> bool {
		self.knee.is_none()
	}
	/// Notes that the link ran out at `rate` and sends `keep` of it from here.
	fn back_off(&mut self, rate: u32, keep: f64, now: Instant) -> u32 {
		let again = self
			.knee
			.filter(|knee| knee.rate.abs_diff(rate) <= knee.rate / 10);
		self.knee = Some(Knee {
			rate,
			hits: again.map_or(1, |knee| (knee.hits + 1).min(4)),
		});
		self.cut = Some(now);
		self.grown = now;
		self.trying = false;
		(f64::from(rate) * keep) as u32
	}
	pub fn tick(&mut self, now: Instant) -> Option<u32> {
		let window = now.duration_since(self.at);
		if window < DECIDE {
			return None;
		}
		self.at = now;
		// Packets leave nearly full; half the target is enough to learn from.
		let used = f64::from(self.sent) * (MTU * 8) as f64
			>= f64::from(self.target) * window.as_secs_f64() / 2.0;
		let reported = f64::from(self.loss.take().unwrap_or(0)) / 256.0;
		// A handful of packets says nothing about a loss rate.
		let counted = if self.sent >= 20 {
			f64::from(self.lost) / f64::from(self.sent)
		} else {
			0.0
		};
		self.light += (counted - self.light) * 0.5;
		let loss = reported.max(counted);
		(self.sent, self.lost) = (0, 0);
		if let Some(estimate) = self.estimate.take() {
			self.limit = Some((estimate, now));
		}
		let floor = MIN_BITRATE.min(self.maximum);
		let ceiling = self
			.limit
			.filter(|(_, at)| now.duration_since(*at) < Duration::from_secs(5))
			.map_or(self.maximum, |(limit, _)| limit.min(self.maximum))
			.max(floor);
		let queued = self.trip.queued(now).unwrap_or_default();
		let [queue_hold, queue_cut] = self.queue;
		let hold = if self.trying { LOSS_TRY } else { LOSS_HOLD };
		let mut target = self.target.min(ceiling);
		let since_cut = self.cut.map_or(Duration::MAX, |at| now.duration_since(at));
		if (loss >= LOSS_CUT || queued >= queue_cut) && since_cut >= SETTLE {
			// Heavy loss cuts in proportion; a growing queue cuts below the rate that
			// filled it, so it drains instead of holding its delay.
			target = self.back_off(target, (1.0 - loss / 2.0).clamp(0.5, 0.85), now);
			// What is still lost once that settled is ours too.
			(self.raised, self.taken) = (Some(now), 0);
		} else if loss >= hold || queued >= queue_hold {
			self.grown = now;
			let ours = self
				.raised
				.is_some_and(|at| now.duration_since(at) < AFTER_GROWTH);
			if ours
				&& self.taken < 3
				&& since_cut >= SETTLE
				&& (reported >= hold || self.light >= hold || queued >= queue_hold)
			{
				self.taken += 1;
				target = self.back_off(target, 0.93, now);
			}
		} else if used
			&& self
				.heard
				.is_some_and(|at| now.duration_since(at) < Duration::from_secs(2))
			&& now.duration_since(self.grown) >= Duration::from_secs(1)
			&& since_cut >= Duration::from_millis(1500)
		{
			// Just under a known limit; past that only to try it again.
			let under = self.knee.map(|knee| (knee.rate / 100 * 97, knee.hits));
			let grown = match under {
				None => target.saturating_add((target / 8).max(50_000)),
				Some((under, _)) if target < under => {
					target.saturating_add((target / 12).max(50_000)).min(under)
				}
				Some((_, hits)) if since_cut < RETRY * (1 << (hits - 1)) => target,
				Some(_) => target.saturating_add((target / 50).max(10_000)),
			};
			if grown > target {
				self.trying =
					self.knee.is_some() && (self.trying || loss.max(self.light) < LOSS_TRY);
				(target, self.grown) = (grown, now);
				(self.raised, self.taken) = (Some(now), 0);
				if self.knee.is_some_and(|knee| target / 11 > knee.rate / 10) {
					self.knee = None;
				}
			}
		}
		target = target.clamp(floor, ceiling);
		if target == self.target {
			return None;
		}
		self.target = target;
		Some(target)
	}
}

/// Round trips of the voice server's UDP pong, which crosses the same uplink queue as
/// the video.
#[derive(Default)]
struct RoundTrip {
	/// Minimum of the current and previous ten seconds, so a changed route is learned.
	floor: [Option<Duration>; 2],
	window: Option<Instant>,
	recent: [Option<(Duration, Instant)>; 2],
}
impl RoundTrip {
	fn add(&mut self, sample: Duration, now: Instant) {
		if self
			.window
			.is_none_or(|at| now.duration_since(at) >= Duration::from_secs(10))
		{
			self.floor = [None, self.floor[0]];
			self.window = Some(now);
		}
		self.floor[0] = Some(self.floor[0].map_or(sample, |floor| floor.min(sample)));
		self.recent = [Some((sample, now)), self.recent[0]];
	}
	fn latest(&self, now: Instant) -> Option<Duration> {
		self.recent[0]
			.filter(|(_, at)| now.duration_since(*at) < Duration::from_secs(1))
			.map(|(sample, _)| sample)
	}
	/// Queueing in the last two samples; one late pong is jitter, not a queue.
	fn queued(&self, now: Instant) -> Option<Duration> {
		let mut recent = self.recent.iter().flatten();
		let fresh = |(sample, at): &(Duration, Instant)| {
			(now.duration_since(*at) < Duration::from_secs(1)).then_some(*sample)
		};
		let sample = fresh(recent.next()?)?.min(fresh(recent.next()?)?);
		let floor = self.floor.iter().flatten().min()?;
		Some(sample.saturating_sub(*floor))
	}
}

const HISTORY_PACKETS: usize = 2048;
const HISTORY_BYTES: usize = 2 * 1024 * 1024;
const HISTORY_AGE: Duration = Duration::from_secs(1);
struct Sent {
	packet: Packet,
	at: Instant,
	retries: u8,
	last_retry: Option<Instant>,
}
impl Sent {
	fn bytes(&self) -> usize {
		std::mem::size_of::<Self>() + self.packet.payload.capacity()
	}
}

/// DAVE ciphertext only, cleared across every encryption transition.
#[derive(Default)]
pub(crate) struct History {
	packets: VecDeque<Sent>,
	bytes: usize,
	pending: VecDeque<u16>,
}
impl History {
	pub fn clear(&mut self) {
		self.packets.clear();
		self.pending.clear();
		self.bytes = 0;
	}
	pub fn expire(&mut self, now: Instant) {
		while self
			.packets
			.front()
			.is_some_and(|sent| now.duration_since(sent.at) >= HISTORY_AGE)
		{
			self.bytes -= self.packets.pop_front().unwrap().bytes();
		}
		if self.packets.is_empty() {
			self.pending.clear();
		}
	}
	pub fn remember(&mut self, packet: Packet, now: Instant) {
		self.expire(now);
		let sent = Sent {
			packet,
			at: now,
			retries: 0,
			last_retry: None,
		};
		let bytes = sent.bytes();
		if bytes > HISTORY_BYTES {
			return;
		}
		while self.packets.len() >= HISTORY_PACKETS || self.bytes + bytes > HISTORY_BYTES {
			self.bytes -= self.packets.pop_front().unwrap().bytes();
		}
		self.bytes += bytes;
		self.packets.push_back(sent);
	}
	/// A cache miss needs an IDR instead of resending media outside the repair window.
	/// Also counts packets asked for the first time, which the rate control reads as loss.
	pub fn request(&mut self, sequences: &[u16], now: Instant) -> (bool, u32) {
		self.expire(now);
		let mut missing = false;
		let mut fresh = 0;
		for &seq in sequences.iter().take(128) {
			let Some(sent) = self
				.packets
				.iter()
				.find(|sent| sent.packet.header[2..4] == seq.to_be_bytes())
			else {
				missing = true;
				continue;
			};
			if sent.retries >= 2 {
				missing = true;
				continue;
			}
			if sent.retries == 0 && !self.pending.contains(&seq) {
				fresh += 1;
			}
			if self.pending.len() < 128
				&& !self.pending.contains(&seq)
				&& sent
					.last_retry
					.is_none_or(|at| now.duration_since(at) >= Duration::from_millis(50))
			{
				self.pending.push_back(seq);
			}
		}
		(missing, fresh)
	}
	pub fn has_pending(&self) -> bool {
		!self.pending.is_empty()
	}
	pub fn repair(&mut self, ssrc: u32, sequence: &mut u16, now: Instant) -> Option<Packet> {
		self.expire(now);
		if ssrc == 0 {
			return None;
		}
		// Drain stale requests in this bounded pass, rather than charging an MTU
		// of repair budget for each one and blocking newer useful retransmissions.
		while let Some(seq) = self.pending.pop_front() {
			let Some(sent) = self
				.packets
				.iter_mut()
				.find(|sent| sent.packet.header[2..4] == seq.to_be_bytes())
			else {
				continue;
			};
			if sent.retries >= 2 {
				continue;
			}
			sent.retries += 1;
			sent.last_retry = Some(now);
			let mut header = sent.packet.header;
			header[1] = (header[1] & 0x80) | 102;
			header[2..4].copy_from_slice(&sequence.to_be_bytes());
			header[8..12].copy_from_slice(&ssrc.to_be_bytes());
			*sequence = sequence.wrapping_add(1);
			let mut payload = Vec::with_capacity(sent.packet.payload.len() + 2);
			payload.extend_from_slice(&seq.to_be_bytes());
			payload.extend_from_slice(&sent.packet.payload);
			return Some(Packet { header, payload });
		}
		None
	}
}

/// Packetize an already DAVE-encrypted Annex-B H.264 frame as RFC 6184 NAL/FU-A RTP.
pub(crate) fn packetize(
	frame: &[u8],
	sequence: &mut u16,
	timestamp: u32,
	ssrc: u32,
) -> Result<Vec<Packet>, &'static str> {
	if frame.len() > MAX_DAVE_FRAME {
		return Err("DAVE H264 frame exceeds the sharing limit");
	}
	let nalus = nalus(frame)?;
	let mut packets = Vec::new();
	for (index, nalu) in nalus.iter().enumerate() {
		if nalu.is_empty() {
			continue;
		}
		let last_nalu = index + 1 == nalus.len();
		if nalu.len() <= MAX_PAYLOAD {
			push(
				&mut packets,
				sequence,
				timestamp,
				ssrc,
				nalu.to_vec(),
				last_nalu,
			)?;
			continue;
		}
		if nalu.len() < 2 {
			return Err("Invalid H264 NAL unit");
		}
		let indicator = (nalu[0] & 0xe0) | 28;
		let kind = nalu[0] & 0x1f;
		let mut offset = 1;
		while offset < nalu.len() {
			let take = (nalu.len() - offset).min(MAX_PAYLOAD - 2);
			let mut payload = Vec::with_capacity(take + 2);
			payload.push(indicator);
			payload.push(
				kind | if offset == 1 { 0x80 } else { 0 }
					| if offset + take == nalu.len() { 0x40 } else { 0 },
			);
			payload.extend_from_slice(&nalu[offset..offset + take]);
			let last = last_nalu && offset + take == nalu.len();
			push(&mut packets, sequence, timestamp, ssrc, payload, last)?;
			offset += take;
		}
	}
	if packets.is_empty() {
		return Err("H264 frame has no NAL units");
	}
	Ok(packets)
}

pub(crate) fn validate_source(frame: &[u8]) -> Result<(), &'static str> {
	if frame.len() > 2 * 1024 * 1024 {
		return Err("H264 frame exceeds the sharing limit");
	}
	nalus(frame).map(|_| ())
}

fn push(
	packets: &mut Vec<Packet>,
	sequence: &mut u16,
	timestamp: u32,
	ssrc: u32,
	payload: Vec<u8>,
	marker: bool,
) -> Result<(), &'static str> {
	if packets.len() == MAX_FRAGMENTS {
		return Err("H264 frame exceeds fragment limit");
	}
	let mut header = [0; RTP_HEADER];
	header[0] = 0x80;
	header[1] = 101 | u8::from(marker) << 7;
	header[2..4].copy_from_slice(&sequence.to_be_bytes());
	header[4..8].copy_from_slice(&timestamp.to_be_bytes());
	header[8..12].copy_from_slice(&ssrc.to_be_bytes());
	*sequence = sequence.wrapping_add(1);
	packets.push(Packet { header, payload });
	Ok(())
}

fn nalus(frame: &[u8]) -> Result<Vec<&[u8]>, &'static str> {
	let mut starts = Vec::new();
	let mut at = 0;
	while at + 3 <= frame.len() {
		let size = if frame[at..].starts_with(&[0, 0, 0, 1]) {
			4
		} else if frame[at..].starts_with(&[0, 0, 1]) {
			3
		} else {
			at += 1;
			continue;
		};
		if starts.len() == MAX_FRAGMENTS {
			return Err("H264 frame exceeds fragment limit");
		}
		starts.push((at, size));
		at += size;
	}
	if starts.is_empty() || starts[0].0 != 0 {
		return Err("H264 frame is not Annex-B");
	}
	let mut out = Vec::with_capacity(starts.len());
	for (index, (start, size)) in starts.iter().enumerate() {
		let end = starts.get(index + 1).map_or(frame.len(), |next| next.0);
		if start + size >= end {
			return Err("H264 frame contains an empty NAL unit");
		}
		out.push(&frame[start + size..end]);
	}
	Ok(out)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{crypto::Dave, test_mls::Delivery};

	fn depacketize(packets: &[Packet]) -> Vec<u8> {
		let mut frame = Vec::new();
		let mut fragmented = false;
		for packet in packets {
			if packet.payload[0] & 0x1f == 28 {
				if packet.payload[1] & 0x80 != 0 {
					assert!(!fragmented);
					frame.extend([0, 0, 0, 1]);
					frame.push((packet.payload[0] & 0xe0) | (packet.payload[1] & 0x1f));
					fragmented = true;
				} else {
					assert!(fragmented);
				}
				frame.extend_from_slice(&packet.payload[2..]);
				if packet.payload[1] & 0x40 != 0 {
					fragmented = false;
				}
			} else {
				assert!(!fragmented);
				frame.extend([0, 0, 0, 1]);
				frame.extend_from_slice(&packet.payload);
			}
		}
		assert!(!fragmented);
		frame
	}
	#[test]
	fn fragments_annex_b_h264_with_a_final_marker() {
		assert!(validate_source(&[0, 0, 0, 1, 0x65, 1, 0, 0, 1]).is_err());
		let mut frame = vec![0, 0, 0, 1, 0x65];
		frame.resize(frame.len() + MAX_PAYLOAD * 2, 7);
		frame.extend([0, 0, 1, 0x41, 9]);
		let mut sequence = 7;
		let packets = packetize(&frame, &mut sequence, 90_000, 11).unwrap();
		assert!(packets.len() > 2 && packets.len() <= MAX_FRAGMENTS);
		assert!(
			packets[..packets.len() - 1]
				.iter()
				.all(|packet| packet.header[1] & 0x80 == 0)
		);
		assert_eq!(packets.last().unwrap().header[1], 101 | 0x80);
		assert!(
			packets
				.iter()
				.all(
					|packet| packet.header.len() + packet.payload.len() + TRANSPORT_OVERHEAD <= MTU
				)
		);
		assert_eq!(packets[0].payload[0] & 0x1f, 28);
		assert_ne!(packets[0].payload[1] & 0x80, 0);
		let mut rebuilt = Vec::new();
		for packet in packets
			.iter()
			.take_while(|packet| packet.payload[0] & 0x1f == 28)
		{
			if packet.payload[1] & 0x80 != 0 {
				rebuilt.push((packet.payload[0] & 0xe0) | (packet.payload[1] & 0x1f));
			}
			rebuilt.extend_from_slice(&packet.payload[2..]);
		}
		assert_eq!(rebuilt, frame[4..5 + MAX_PAYLOAD * 2]);
	}
	#[test]
	fn dave_h264_ciphertext_packetizes_without_extra_start_codes() {
		let server = Delivery::new();
		let mut alice = Dave::new(1, Some(2), 3).unwrap();
		let mut bob = Dave::new(2, Some(1), 3).unwrap();
		alice.session.set_external_sender(&server.external).unwrap();
		bob.session.set_external_sender(&server.external).unwrap();
		let (commit, welcome) = server.add(&mut alice, &bob.key_package().unwrap());
		let mut committed = vec![0, 5];
		committed.extend(commit);
		let mut welcomed = vec![0, 5];
		welcomed.extend(welcome);
		assert_eq!(alice.group_changed(29, &committed).unwrap(), Some(5));
		assert_eq!(bob.group_changed(30, &welcomed).unwrap(), Some(5));
		alice.execute(5).unwrap();
		bob.execute(5).unwrap();

		let mut original = vec![0, 0, 0, 1, 0x67, 0x64, 0, 0x1f, 0xac, 0xd9, 0x40];
		original.extend([0, 0, 0, 1, 0x65, 0x88]);
		original.resize(original.len() + MAX_PAYLOAD * 2, 7);
		let encrypted = alice
			.session
			.encrypt(davey::MediaType::VIDEO, davey::Codec::H264, &original)
			.unwrap()
			.into_owned();
		assert_eq!(nalus(&encrypted).unwrap().len(), 2);
		let mut sequence = 0;
		let packets = packetize(&encrypted, &mut sequence, 90_000, 11).unwrap();
		let restored = depacketize(&packets);
		assert_eq!(restored, encrypted);
		assert_eq!(
			bob.session
				.decrypt(1, davey::MediaType::VIDEO, &restored)
				.unwrap(),
			original
		);
	}
	/// A sender behind an uplink of `capacity` bit/s with a drop-tail buffer of `buffer` and
	/// a 40 ms path.
	#[derive(Clone, Copy)]
	struct Link {
		capacity: f64,
		buffer: Duration,
		/// The UDP pings are answered.
		pongs: bool,
		/// Viewers ask for lost packets again; without that only receiver reports tell.
		nacks: bool,
		/// Lost along the way whatever the rate.
		noise: f64,
		/// The REMB after so many seconds. Discord's is always 4.2 Mbps.
		remb: fn(u32) -> u32,
	}
	const LINK: Link = Link {
		capacity: 50_000_000.0,
		buffer: Duration::from_millis(500),
		pongs: true,
		nacks: true,
		noise: 0.0,
		remb: |_| 4_200_000,
	};
	/// One second of a share: queue delay (ms) and target at its end, and the part lost.
	#[derive(Clone, Copy, Debug)]
	struct Second {
		queue: f64,
		target: u32,
		loss: f64,
	}
	fn uplink(link: Link, seconds: u32) -> Vec<Second> {
		let start = Instant::now();
		let mut rate = Rate::new(12_000_000, start);
		let step = Duration::from_millis(10);
		let (mut queue, mut sent, mut lost) = (0.0_f64, 0.0, 0.0);
		let mut whole = [0.0_f64; 2];
		let mut trace = Vec::new();
		for index in 1..=seconds * 100 {
			let now = start + step * index;
			let bits = f64::from(rate.target) * step.as_secs_f64();
			queue = (queue + bits - link.capacity * step.as_secs_f64()).max(0.0);
			let overflow = (queue - link.capacity * link.buffer.as_secs_f64()).max(0.0);
			queue -= overflow;
			let (packets, missing) = (bits / 9600.0, (overflow + bits * link.noise) / 9600.0);
			sent += packets;
			lost += missing;
			// Whole packets, carrying the rest over.
			whole[0] += packets;
			whole[1] += missing;
			rate.sent(whole[0] as u32, 0);
			if link.nacks {
				rate.nacked(whole[1] as u32);
			}
			whole = whole.map(f64::fract);
			if link.pongs && index % 25 == 0 {
				rate.round_trip(Duration::from_secs_f64(0.04 + queue / link.capacity), now);
			}
			if index % 100 == 0 {
				let loss: f64 = lost / sent.max(1.0);
				let fraction = (loss * 256.0).min(255.0) as u8;
				rate.observe(Some(fraction), Some((link.remb)(index / 100)), now);
				(sent, lost) = (0.0, 0.0);
				trace.push(Second {
					queue: queue / link.capacity * 1000.0,
					target: rate.target,
					loss,
				});
			}
			rate.tick(now);
		}
		trace
	}
	/// Mean target in Mbps, its lowest and highest, mean loss in percent and worst queue in ms.
	fn summary(name: &str, trace: &[Second]) -> [f64; 5] {
		let targets = || trace.iter().map(|second| f64::from(second.target) / 1e6);
		let count = trace.len() as f64;
		let all = [
			targets().sum::<f64>() / count,
			targets().fold(f64::MAX, f64::min),
			targets().fold(0.0, f64::max),
			trace.iter().map(|second| second.loss).sum::<f64>() / count * 100.0,
			trace.iter().map(|second| second.queue).fold(0.0, f64::max),
		];
		eprintln!(
			"{name}: {:.2} Mbps ({:.2} to {:.2}), loss {:.2}%, queue {:.0} ms worst",
			all[0], all[1], all[2], all[3], all[4]
		);
		all
	}

	#[test]
	fn a_weak_uplink_settles_below_its_capacity_without_a_queue() {
		let weak = Link {
			capacity: 2_000_000.0,
			..LINK
		};
		let trace = uplink(weak, 60);
		let [mean, low, _, _, worst] = summary("2 Mbps uplink", &trace[5..]);
		assert!(worst < 120.0, "queue reached {worst:.0} ms: {trace:?}");
		assert!((1.7..2.0).contains(&mean), "{trace:?}");
		assert!(low > 1.4, "{trace:?}");
	}

	#[test]
	fn loss_alone_still_finds_a_weak_uplink() {
		// Without pongs only overflow loss signals, so the queue fills before each cut,
		// but the target still settles under the capacity instead of holding the REMB.
		let weak = Link {
			capacity: 2_000_000.0,
			buffer: Duration::from_millis(100),
			pongs: false,
			..LINK
		};
		let trace = uplink(weak, 60);
		let [mean, _, _, loss, _] = summary("2 Mbps without pongs", &trace[10..]);
		assert!(mean < 2.0 && loss < 1.0, "{trace:?}");
	}

	#[test]
	fn a_clean_link_climbs_past_a_constant_remb_to_the_maximum_and_stays() {
		let trace = uplink(LINK, 40);
		let reached = trace
			.iter()
			.position(|second| second.target == 12_000_000)
			.expect("the maximum");
		eprintln!("12 Mbps after {} s", reached + 1);
		assert!(reached < 20, "{trace:?}");
		assert!(
			trace[reached..]
				.iter()
				.all(|second| second.target == 12_000_000)
		);
		assert!(trace[..3].iter().all(|second| second.target <= 3_360_000));
	}

	#[test]
	fn a_remb_that_moves_still_caps() {
		// It rises and falls like an estimate: the target stays under it.
		let moving = Link {
			remb: |second| 5_000_000 + second % 7 * 300_000,
			..LINK
		};
		let trace = uplink(moving, 60);
		summary("REMB of 5 to 6.8 Mbps", &trace[10..]);
		assert!(
			trace.iter().all(|second| second.target <= 5_440_000),
			"{trace:?}"
		);
		// A sudden drop after a long still time takes the target along at once.
		let drops = Link {
			remb: |second| if second < 40 { 4_200_000 } else { 1_500_000 },
			..LINK
		};
		let trace = uplink(drops, 43);
		assert_eq!(trace[38].target, 12_000_000);
		assert!(trace[41].target <= 1_200_000, "{trace:?}");
	}

	#[test]
	fn a_server_that_drops_above_a_limit_is_found_and_left_alone() {
		for (nacks, limit) in [(true, 6.0), (false, 6.0), (true, 8.5), (false, 3.8)] {
			let policed = Link {
				capacity: limit * 1e6,
				buffer: Duration::ZERO,
				nacks,
				..LINK
			};
			let trace = uplink(policed, 180);
			let settled = &trace[30..];
			let name = format!("dropping above {limit} Mbps, nacks {nacks}");
			let [mean, low, high, loss, _] = summary(&name, settled);
			assert!(mean > limit * 0.9 && mean < limit, "{trace:?}");
			assert!(low > limit * 0.85 && high < limit * 1.06, "{trace:?}");
			assert!(loss < 0.3, "{trace:?}");
			// It holds still: retries come tens of seconds apart.
			let moves = settled
				.windows(2)
				.filter(|pair| pair[0].target != pair[1].target)
				.count();
			assert!(moves < 45, "{moves} moves: {trace:?}");
		}
	}

	#[test]
	fn loss_that_is_not_ours_does_not_starve_the_picture() {
		// A weak Wi-Fi loses 1% whatever the rate, or 4% from the start.
		let one = uplink(
			Link {
				noise: 0.01,
				..LINK
			},
			60,
		);
		let [mean, ..] = summary("1% noise", &one[30..]);
		assert!(mean > 11.0, "{one:?}");
		let four = uplink(
			Link {
				noise: 0.04,
				..LINK
			},
			60,
		);
		let [_, low, ..] = summary("4% noise", &four);
		assert!(low >= 2.4, "{four:?}");
	}

	#[test]
	fn a_large_picture_leaves_quickly_on_a_clean_link() {
		// A 60 KB scene change at Discord's 3.4 Mbps, on 1 ms timer wakes.
		let drain = |rush: bool| {
			let packets = (0..51)
				.map(|_| Packet {
					header: [0; RTP_HEADER],
					payload: vec![0; MAX_PAYLOAD],
				})
				.collect();
			let start = Instant::now();
			let mut pacer = Pacer::new();
			pacer.queue(packets, start, rush);
			let mut now = start;
			let mut most = 0;
			while !pacer.is_empty() {
				most = most.max(pacer.next_batch(now, 3_360_000).count());
				now = pacer.deadline.max(now + Duration::from_millis(1));
			}
			(now.duration_since(start).as_millis(), most)
		};
		let (fast, slow) = (drain(true), drain(false));
		eprintln!(
			"60 KB at 3.36 Mbps: {} ms, paced by the target {} ms",
			fast.0, slow.0
		);
		assert!(fast.0 <= 27 && slow.0 >= 50, "{fast:?} {slow:?}");
		assert!(fast.1 <= 12, "still no burst at line rate: {fast:?}");
	}

	#[test]
	fn nacks_cut_the_target_within_a_quarter_second_and_silence_never_grows_it() {
		let start = Instant::now();
		let mut rate = Rate::new(12_000_000, start);
		assert_eq!(rate.target, START_BITRATE);
		for second in 1..10 {
			assert_eq!(rate.tick(start + Duration::from_secs(second)), None);
		}
		let now = start + Duration::from_secs(10);
		rate.sent(100, 0);
		rate.nacked(20);
		assert_eq!(rate.tick(now), Some(2_125_000));
		// A further cut waits for the first to drain the queue.
		rate.sent(100, 0);
		rate.nacked(20);
		assert_eq!(rate.tick(now + DECIDE), None);
		rate.sent(100, 0);
		rate.nacked(20);
		assert!(
			rate.tick(now + SETTLE)
				.is_some_and(|target| target < 2_125_000)
		);
	}

	#[test]
	fn a_still_picture_never_grows_the_target() {
		let start = Instant::now();
		let mut rate = Rate::new(12_000_000, start);
		let mut run = |from: u32, packets: u32| {
			for index in from..from + 40 {
				let now = start + DECIDE * index;
				rate.round_trip(Duration::from_millis(40), now);
				rate.sent(packets, 0);
				rate.tick(now);
			}
			rate.target
		};
		assert_eq!(run(1, 5), START_BITRATE);
		assert!(run(41, 100) > START_BITRATE);
	}

	#[test]
	fn one_late_pong_is_jitter_but_two_are_a_queue() {
		let start = Instant::now();
		let mut trip = RoundTrip::default();
		for index in 0..4 {
			trip.add(Duration::from_millis(40), start + DECIDE * index);
		}
		let now = start + DECIDE * 4;
		trip.add(Duration::from_millis(200), now);
		assert_eq!(trip.queued(now), Some(Duration::ZERO));
		trip.add(Duration::from_millis(150), now + DECIDE);
		assert_eq!(trip.queued(now + DECIDE), Some(Duration::from_millis(110)));
		assert_eq!(trip.queued(now + Duration::from_secs(2)), None);
	}
}
