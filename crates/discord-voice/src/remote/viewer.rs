//! The controlling PC: reassembles and decodes the host's video, plays its audio and sends
//! mouse and keyboard input.
use super::{
	End, Input, Link, MouseButton, Packet, Permission, Shared, Wake, playback::Player, stopped,
	wire,
};
use crate::video_receive::{self, DecoderQueue, Encoded, VideoSink};
use platform::peer_cursor::Shape;
use platform::video::Picture;
use std::sync::{
	Arc, Mutex, PoisonError,
	atomic::{AtomicU8, AtomicU32, Ordering},
};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

#[derive(Clone, Copy, Debug, Default)]
pub struct ViewerStatus {
	pub connected: bool,
	/// The host finished setup and sent its first state.
	pub started: bool,
	pub ended: Option<End>,
	pub permission: Option<Permission>,
	/// Paused by the host, or `taken`.
	pub paused: bool,
	/// The host holds its take-over key and uses its own mouse and keyboard.
	pub taken: bool,
	/// How many states reported a click or key that Leech on the host ignored.
	pub refused_own: u32,
	/// How many states reported input for a program running as administrator there.
	pub refused_elevated: u32,
	/// How many states reported that they tried to turn that PC off.
	pub refused_power: u32,
	pub audio: bool,
	/// Host screen in pixels.
	pub screen: (u32, u32),
	pub relative_mouse: bool,
	/// The host's pointer still shows then, held in place by a game.
	pub pointer_shown: bool,
	/// Counts per inch of the host's own mouse, once it says.
	pub dpi: Option<u16>,
	pub rtt_ms: u32,
	/// The part of each picture that shows the host screen, as fractions of the picture
	/// (x, y, width, height); the rest is letterbox. Draw this part and map the pointer over
	/// it to [`Input::Move`] fractions. Valid once `started`.
	pub content: [f32; 4],
	/// The host's own pointer, as fractions of its screen, while it shows there. The picture
	/// leaves it out.
	pub their_pointer: Option<(f32, f32)>,
	/// How often that changed.
	pub their_moves: u32,
	/// What the cursor looks like under this side's pointer: a `platform::peer_cursor::LOOKS`
	/// index.
	pub look: u8,
}

/// Frames waiting for missing fragments are given up after this at the latest.
const FRAME_WAIT: Duration = Duration::from_millis(150);
/// Frames kept while an older one waits for its fragments: as many as the decoder's queue takes.
const MAX_PARTIAL: usize = 16;
/// Something later came this long ago: what is missing got lost, not overtaken.
const REORDER: Duration = Duration::from_millis(2);
/// Nothing more of a frame came for this long, and nothing later either: its end got lost.
const QUIET: Duration = Duration::from_millis(10);
/// Lost fragments come again within the round trip, a quarter of it and this.
const RESEND_MARGIN: Duration = Duration::from_millis(8);
/// Times a frame's fragments are asked for before a keyframe is.
const ASKS: u8 = 2;
/// Hosts before 0.1.37 never resend. After this many frames in vain none is waited for.
const UNANSWERED: u32 = 3;
/// How often frames that wait are looked at when nothing arrives.
const CHASE: Duration = Duration::from_millis(2);
const KEYFRAME_SPACING: Duration = Duration::from_millis(300);
const TICK: Duration = Duration::from_millis(50);
/// Loss reports every tenth tick, once enough datagrams arrived to judge.
const LOSS_TICKS: u32 = 10;
const LOSS_SAMPLE: u64 = 20;
/// What this side is up to goes out every other tick, and at once when it changes.
const VIEW_TICKS: u32 = 2;
/// 120 pictures a second once this many came back from the decoder in under [`FAST_DECODE`] on
/// average; back to 60 for good above [`SLOW_DECODE`], where they would pile up.
const FAST_AFTER: u32 = 60;
const FAST_DECODE: f32 = 0.0075;
const SLOW_DECODE: f32 = 0.011;
/// The decoder keys its state by user; remote control has one source.
const SOURCE: u64 = 1;
/// This PC's pointer picture goes to the host again this often, in case a piece got lost.
const POINTER_EVERY: Duration = Duration::from_secs(2);

pub struct Viewer {
	link: Link,
	picture: Arc<Mutex<Option<Picture>>>,
	view: Arc<View>,
	input: Mutex<Inputs>,
}

#[derive(Default)]
struct Inputs {
	sequence: u32,
	/// The last batch, repeated in the next datagram.
	previous: Vec<u8>,
}

struct View {
	remote: Mutex<ViewerStatus>,
	volume: Arc<AtomicU32>,
	/// [`wire::VIEW_AWAY`] and [`wire::VIEW_FAST`].
	flags: AtomicU8,
	decoding: Mutex<Decoding>,
	/// The host's own pointer picture, until the window takes it.
	pointer: Mutex<Option<Shape>>,
}

/// How long pictures take through the decoder, to ask for as many as it can do.
#[derive(Default)]
struct Decoding {
	fed: Option<Instant>,
	pictures: u32,
	average: f32,
	/// It fell behind at 120 a second once.
	slow: bool,
}

impl Decoding {
	/// A picture came out `now`; whether 120 a second are fine.
	fn done(&mut self, now: Instant) -> bool {
		if let Some(fed) = self.fed.take() {
			// A lost picture holds the next ones back; that says little about the decoder.
			let took = now.duration_since(fed).as_secs_f32().min(0.05);
			self.pictures += 1;
			self.average += (took - self.average) / self.pictures.min(FAST_AFTER) as f32;
		}
		if self.pictures >= FAST_AFTER && self.average > SLOW_DECODE {
			self.slow = true;
		}
		self.pictures >= FAST_AFTER
			&& !self.slow
			&& self.average < (FAST_DECODE + SLOW_DECODE) / 2.0
	}
}

impl Viewer {
	/// Starts decoding and waits for the host's first state. `wake` runs per picture and on
	/// every state change. Tasks run on the link's own media thread, so `runtime` is unused.
	pub fn start(
		mut link: Link,
		_runtime: &tokio::runtime::Handle,
		wake: impl Fn() + Send + Sync + 'static,
	) -> Result<Self, &'static str> {
		let shared = link.shared.clone();
		let wake: Wake = Arc::new(wake);
		shared.set_wake(wake.clone());
		let Some(inbox) = link.inbox.take() else {
			return Err("Remote control link already in use");
		};
		let view = Arc::new(View {
			remote: Mutex::new(ViewerStatus {
				content: [0.0, 0.0, 1.0, 1.0],
				..ViewerStatus::default()
			}),
			volume: Arc::new(AtomicU32::new(1f32.to_bits())),
			flags: AtomicU8::new(0),
			decoding: Mutex::new(Decoding::default()),
			pointer: Mutex::new(None),
		});
		let picture = Arc::new(Mutex::new(None));
		let slot = picture.clone();
		let picture_wake = wake.clone();
		let decoded = view.clone();
		let sink: VideoSink = Arc::new(move |frame: video_receive::RemoteFrame| {
			if frame.picture.is_valid() {
				store(&slot, frame.picture);
				picture_wake();
			}
			let fast = decoded
				.decoding
				.lock()
				.unwrap_or_else(PoisonError::into_inner)
				.done(Instant::now());
			decoded.flag(wire::VIEW_FAST, fast);
		});
		let (decoder, lost) = match video_receive::spawn_decoder(sink) {
			Ok(decoder) => decoder,
			Err(error) => {
				shared.finish(End::Failed(error), Some(wire::BYE_FAILED));
				return Err(error);
			}
		};
		shared.runtime.spawn(run(
			shared.clone(),
			inbox,
			decoder,
			lost,
			view.clone(),
			wake,
		));
		Ok(Self {
			link,
			picture,
			view,
			input: Mutex::new(Inputs::default()),
		})
	}

	/// Newest decoded picture since the last call.
	pub fn take_picture(&self) -> Option<Picture> {
		self.picture
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.take()
	}

	/// The picture of the host's own pointer, once it came or changed.
	pub fn take_pointer(&self) -> Option<Shape> {
		self.view
			.pointer
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.take()
	}

	/// Sends inputs at once. Each datagram goes out twice and repeats the previous batch, so
	/// neither a lost datagram nor a short burst of loss drops a key press.
	pub fn send(&self, inputs: &[Input]) {
		self.transmit(inputs, 2);
	}

	/// Sends pointer motion at once, each datagram a single time: the next one, milliseconds
	/// later, repeats it. Whoever sends follows the last motion with [`Self::send`].
	pub fn send_motion(&self, inputs: &[Input]) {
		self.transmit(inputs, 1);
	}

	fn transmit(&self, inputs: &[Input], times: usize) {
		if inputs.is_empty() || !self.view.started() {
			return;
		}
		let mut state = self.input.lock().unwrap_or_else(PoisonError::into_inner);
		for batch in inputs.chunks(wire::MAX_BATCH) {
			let mut encoded = Vec::with_capacity(1 + batch.len() * wire::MAX_INPUT);
			wire::put_batch(&mut encoded, batch);
			state.sequence = state.sequence.wrapping_add(1);
			let first = if state.previous.is_empty() {
				state.sequence
			} else {
				state.sequence.wrapping_sub(1)
			};
			let mut payload = Vec::with_capacity(4 + state.previous.len() + encoded.len());
			payload.extend_from_slice(&first.to_le_bytes());
			payload.extend_from_slice(&state.previous);
			payload.extend_from_slice(&encoded);
			for _ in 0..times {
				self.link.shared.try_send(wire::INPUT, &payload);
			}
			state.previous = encoded;
		}
	}

	/// Every 100 ms while controlling: what the viewer holds, so the host can repair losses.
	pub fn held(&self, keys: &[(u16, bool)], buttons: &[MouseButton]) {
		if !self.view.started() {
			return;
		}
		let sequence = self
			.input
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.sequence;
		self.link
			.shared
			.try_send(wire::HELD, &wire::Held::encode(sequence, keys, buttons));
	}

	/// The one in control is in another window: the host lets go of everything and waits.
	pub fn set_away(&self, away: bool) {
		if self.view.flag(wire::VIEW_AWAY, away) && self.view.started() {
			let flags = self.view.flags.load(Ordering::Relaxed);
			self.link.shared.try_send(wire::VIEW, &[flags]);
			self.link.shared.try_send(wire::VIEW, &[flags]);
		}
	}

	/// Host audio playback gain, 0 to 2.
	pub fn set_volume(&self, volume: f32) {
		let volume = if volume.is_finite() {
			volume.clamp(0.0, 2.0)
		} else {
			0.0
		};
		self.view.volume.store(volume.to_bits(), Ordering::Relaxed);
	}

	pub fn status(&self) -> ViewerStatus {
		let shared = &self.link.shared;
		ViewerStatus {
			connected: shared.connected(),
			ended: shared.ended(),
			rtt_ms: shared.rtt(),
			..*self
				.view
				.remote
				.lock()
				.unwrap_or_else(PoisonError::into_inner)
		}
	}

	pub fn end(&self) {
		self.link
			.shared
			.finish(End::ByViewer, Some(wire::BYE_ENDED));
	}
}

impl View {
	fn started(&self) -> bool {
		self.remote
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.started
	}

	/// Sets or clears one flag; true when that changed it.
	fn flag(&self, flag: u8, on: bool) -> bool {
		let before = if on {
			self.flags.fetch_or(flag, Ordering::Relaxed)
		} else {
			self.flags.fetch_and(!flag, Ordering::Relaxed)
		};
		(before & flag != 0) != on
	}

	/// Applies a host state; true when anything visible changed.
	fn update(&self, state: wire::State) -> bool {
		let (width, height) = (f32::from(state.stream.0), f32::from(state.stream.1));
		let content = if width > 0.0 && height > 0.0 && state.content[2] > 0 && state.content[3] > 0
		{
			[
				f32::from(state.content[0]) / width,
				f32::from(state.content[1]) / height,
				f32::from(state.content[2]) / width,
				f32::from(state.content[3]) / height,
			]
		} else {
			[0.0, 0.0, 1.0, 1.0]
		};
		let mut remote = self.remote.lock().unwrap_or_else(PoisonError::into_inner);
		let next = ViewerStatus {
			started: true,
			permission: state.permission,
			paused: state.paused,
			taken: state.taken,
			refused_own: remote
				.refused_own
				.wrapping_add(u32::from(state.refused_own)),
			refused_elevated: remote
				.refused_elevated
				.wrapping_add(u32::from(state.refused_elevated)),
			refused_power: remote
				.refused_power
				.wrapping_add(u32::from(state.refused_power)),
			audio: state.audio,
			screen: (u32::from(state.screen.0), u32::from(state.screen.1)),
			relative_mouse: state.relative_mouse,
			pointer_shown: state.pointer_shown,
			content,
			..*remote
		};
		let visible = |status: &ViewerStatus| {
			(
				status.started,
				status.permission,
				status.paused,
				status.taken,
				status.refused_own,
				(status.refused_elevated, status.refused_power),
				status.audio,
				status.screen,
				(status.relative_mouse, status.pointer_shown),
				status.content,
			)
		};
		let changed = visible(&remote) != visible(&next);
		*remote = next;
		changed
	}
}

/// Keeps only the newest picture, reusing its buffer while the window has not taken it.
fn store(slot: &Mutex<Option<Picture>>, picture: Picture<&[u8]>) {
	let mut slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
	let mut data = slot.take().map(|old| old.data).unwrap_or_default();
	data.clear();
	data.extend_from_slice(picture.data);
	*slot = Some(picture.with_data(data));
}

async fn run(
	shared: Arc<Shared>,
	mut inbox: mpsc::Receiver<Packet>,
	decoder: DecoderQueue,
	lost: video_receive::Lost,
	view: Arc<View>,
	wake: Wake,
) {
	let mut stop = shared.stop.subscribe();
	let mut frames = Reassembly::default();
	let mut requested = Instant::now();
	let mut player: Option<Player> = None;
	let mut tick = tokio::time::interval(TICK);
	tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
	let mut chase = tokio::time::interval(CHASE);
	chase.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
	let mut ticks = 0u32;
	let mut sampled = (0, 0);
	let mut seen = Seen::new();
	// The host draws this PC's pointer as its user set it up.
	let pointer = platform::peer_cursor::own_pointer()
		.map(|shape| wire::pointer_pieces(&shape))
		.unwrap_or_default();
	let mut pointer_sent: Option<Instant> = None;
	let mut pieces = wire::PointerPieces::default();
	let mut placed: Option<u16> = None;
	loop {
		tokio::select! {
			() = stopped(&mut stop) => break,
			packet = inbox.recv() => {
				let Some((kind, payload)) = packet else { break };
				match kind {
					wire::STATE => {
						if let Some(state) = wire::State::read(&payload)
							&& view.update(state)
						{
							wake();
						}
					}
					wire::VIDEO | wire::REPAIR => {
						let now = Instant::now();
						if kind == wire::VIDEO {
							if let Some(fragment) = wire::Fragment::read(&payload) {
								frames.push(&fragment, now);
							}
						} else if let Some(repair) = wire::Fragment::read_repair(&payload) {
							frames.repair(&repair, now);
						}
						while let Some((data, keyframe)) = frames.next() {
							seen.pictures += 1;
							let frame = Encoded { user: SOURCE, data, keyframe };
							// The oldest one still inside counts, so a queue shows as a slow decoder.
							view.decoding.lock().unwrap_or_else(PoisonError::into_inner).fed.get_or_insert_with(Instant::now);
							if !matches!(video_receive::offer(&decoder, frame), Ok(true)) {
								frames.lose();
							}
						}
					}
					wire::MOUSE => {
						if let Some(dpi) = wire::Reader(&payload).u16() {
							view.remote.lock().unwrap_or_else(PoisonError::into_inner).dpi = (dpi > 0).then_some(dpi);
						}
					}
					wire::PLACE => {
						if let Some(place) = wire::Place::read(&payload)
							&& placed.is_none_or(|last| place.sequence.wrapping_sub(last) as i16 > 0)
						{
							placed = Some(place.sequence);
							let mut remote = view.remote.lock().unwrap_or_else(PoisonError::into_inner);
							let changed = (remote.their_pointer, remote.look) != (place.at, place.look);
							(remote.their_pointer, remote.look) = (place.at, place.look);
							remote.their_moves = remote.their_moves.wrapping_add(u32::from(changed));
							drop(remote);
							if changed {
								wake();
							}
						}
					}
					wire::POINTER => {
						if let Some(shape) = pieces.take(&payload) {
							*view.pointer.lock().unwrap_or_else(PoisonError::into_inner) = Some(shape);
							wake();
						}
					}
					wire::AUDIO => player
						.get_or_insert_with(|| Player::start(view.volume.clone()))
						.push(payload),
					_ => {}
				}
			}
			_ = chase.tick(), if !frames.partial.is_empty() => {}
			_ = tick.tick() => {
				// The decoder failed a picture: it waits for a keyframe too.
				if !std::mem::take(&mut *lost.lock().unwrap_or_else(PoisonError::into_inner)).is_empty() {
					frames.lose();
				}
				ticks = ticks.wrapping_add(1);
				if ticks.is_multiple_of(VIEW_TICKS) && view.started() {
					shared.send(wire::VIEW, &[view.flags.load(Ordering::Relaxed)]).await;
				}
				if view.started() && pointer_sent.is_none_or(|at| at.elapsed() >= POINTER_EVERY) {
					pointer_sent = Some(Instant::now());
					for piece in &pointer {
						shared.send(wire::POINTER, piece).await;
					}
				}
				if ticks.is_multiple_of(LOSS_TICKS) && view.started() {
					let now = (shared.highest.load(Ordering::Relaxed), shared.received.load(Ordering::Relaxed));
					let expected = now.0.saturating_sub(sampled.0);
					if expected >= LOSS_SAMPLE {
						let missing = expected.saturating_sub(now.1.saturating_sub(sampled.1));
						let permille = (missing * 1000 / expected).min(1000) as u16;
						shared.send(wire::LOSS, &permille.to_le_bytes()).await;
						sampled = now;
						seen.loss = seen.loss.max(permille);
					}
					seen.rtt(shared.rtt());
					seen.screen = view.remote.lock().unwrap_or_else(PoisonError::into_inner).screen;
					seen.hardware |= decoder.counters.hardware.load(Ordering::Relaxed) > 0;
					seen.software |= decoder.counters.software.load(Ordering::Relaxed) > 0;
				}
			}
		}
		let trip = Duration::from_millis(shared.rtt().into());
		for request in frames.chase(Instant::now(), trip) {
			shared.send(wire::RESEND, &request).await;
		}
		if frames.wants_keyframe() && view.started() && requested.elapsed() >= KEYFRAME_SPACING {
			requested = Instant::now();
			seen.keyframes += 1;
			shared.send(wire::KEYFRAME, &[]).await;
		}
	}
	let decode = view
		.decoding
		.lock()
		.unwrap_or_else(PoisonError::into_inner)
		.average;
	(seen.resent, seen.given_up) = (frames.resent, frames.given_up);
	seen.note(decode);
}

/// What a viewing session was like, for the journal: where its delay came from.
struct Seen {
	began: Instant,
	pictures: u32,
	keyframes: u32,
	/// Fragments that came again, and frames whose fragments never all did.
	resent: u32,
	given_up: u32,
	/// The worst loss reported, per mille.
	loss: u16,
	/// Round trips sampled every half second, up to an hour of them.
	rtts: Vec<u32>,
	/// The host's screen, in pixels.
	screen: (u32, u32),
	/// Pictures went through the graphics card's decoder, or software.
	hardware: bool,
	software: bool,
}

impl Seen {
	fn new() -> Self {
		Self {
			began: Instant::now(),
			pictures: 0,
			keyframes: 0,
			resent: 0,
			given_up: 0,
			loss: 0,
			rtts: Vec::new(),
			screen: (0, 0),
			hardware: false,
			software: false,
		}
	}

	fn rtt(&mut self, rtt: u32) {
		if rtt > 0 && self.rtts.len() < 7200 {
			self.rtts.push(rtt);
		}
	}

	fn summary(&mut self, decode: f32) -> Option<String> {
		let seconds = self.began.elapsed().as_secs_f32();
		if self.pictures == 0 || seconds < 1.0 {
			return None;
		}
		self.rtts.sort_unstable();
		let at = |part: usize| self.rtts.get((self.rtts.len() - 1) * part / 100).copied();
		let rtt = match (at(0), at(50), at(95)) {
			(Some(low), Some(median), Some(high)) => {
				format!("round trip {low}/{median}/{high} ms (low/median/95%)")
			}
			_ => "round trip unknown".to_owned(),
		};
		let decoder = match (self.hardware, self.software) {
			(true, true) => " (graphics card, then software)",
			(true, false) => " (graphics card)",
			(false, true) => " (software)",
			(false, false) => "",
		};
		Some(format!(
			"viewed {seconds:.0} s of {}x{}: {} pictures ({:.0} a second), {rtt}, decode {:.1} ms{decoder}, {} keyframes asked, {} fragments resent, {} pictures given up, loss up to {}.{}%",
			self.screen.0,
			self.screen.1,
			self.pictures,
			self.pictures as f32 / seconds,
			decode * 1000.0,
			self.keyframes,
			self.resent,
			self.given_up,
			self.loss / 10,
			self.loss % 10,
		))
	}

	fn note(mut self, decode: f32) {
		if let Some(summary) = self.summary(decode) {
			client_core::journal::note("remote", summary);
		}
	}
}

/// Rebuilds access units from fragments and hands them out in order. What got lost and no repair
/// makes up for is asked for again; the frames after it wait meanwhile. Only when that does not
/// come in time is the frame given up, and predicted frames are then skipped until a keyframe.
pub(super) struct Reassembly {
	/// Every frame after `last` that something is known of, in order and without gaps. While a
	/// keyframe is needed the first is one.
	partial: Vec<Partial>,
	/// Newest frame handed out or given up; older fragments are late.
	last: u32,
	need_keyframe: bool,
	/// The newest frame asked for again, and how many were in vain since the host last answered.
	asked: u32,
	unanswered: u32,
	pub(super) resent: u32,
	pub(super) given_up: u32,
}

struct Partial {
	id: u32,
	got: usize,
	keyframe: bool,
	/// Empty until something of the frame came, as is `data`.
	received: Vec<bool>,
	data: Vec<u8>,
	/// Empty where a repair has not come or is used up.
	repairs: Vec<Vec<u8>>,
	len: usize,
	started: Instant,
	/// When something of it came last, and since when what is missing should have been here.
	heard: Instant,
	over: Option<Instant>,
	/// When it was asked for again, and how often.
	asked: Option<Instant>,
	asks: u8,
}

impl Partial {
	fn new(id: u32, now: Instant) -> Self {
		Self {
			id,
			got: 0,
			keyframe: false,
			received: Vec::new(),
			data: Vec::new(),
			repairs: Vec::new(),
			len: 0,
			started: now,
			heard: now,
			over: None,
			asked: None,
			asks: 0,
		}
	}

	fn whole(&self) -> bool {
		!self.received.is_empty() && self.got == self.received.len()
	}
}

impl Default for Reassembly {
	fn default() -> Self {
		Self {
			partial: Vec::with_capacity(MAX_PARTIAL),
			last: 0,
			// The decoder starts from a keyframe; the host's first picture is one.
			need_keyframe: true,
			asked: 0,
			unanswered: 0,
			resent: 0,
			given_up: 0,
		}
	}
}

impl Reassembly {
	/// The decoder cannot go on: whatever builds on the frames so far is no use.
	pub(super) fn lose(&mut self) {
		self.need_keyframe = true;
		let key = self.partial.iter().position(|partial| partial.keyframe);
		self.skip(key.unwrap_or(self.partial.len()));
	}

	/// Leaves the first `count` frames out.
	fn skip(&mut self, count: usize) {
		for partial in self.partial.drain(..count) {
			self.last = partial.id;
			self.given_up += u32::from(!partial.whole());
		}
	}

	/// The frame handed out last.
	#[cfg(test)]
	pub(super) fn last(&self) -> u32 {
		self.last
	}

	/// A keyframe is needed and none is on its way in.
	pub(super) fn wants_keyframe(&self) -> bool {
		self.need_keyframe && self.partial.is_empty()
	}

	/// The frame `fragment` belongs to, unless that is over.
	fn frame(&mut self, fragment: &wire::Fragment, now: Instant) -> Option<usize> {
		if fragment.frame == self.asked {
			self.unanswered = 0;
		}
		if fragment.frame <= self.last {
			return None;
		}
		let count = usize::from(fragment.count);
		let newest = |frames: &Self| frames.partial.last().map_or(frames.last, |last| last.id);
		let ahead = fragment.frame.saturating_sub(newest(self)) as usize;
		let held: usize = self.partial.iter().map(|other| other.received.len()).sum();
		if ahead > MAX_PARTIAL - self.partial.len() || held + count > 2 * wire::MAX_FRAGMENTS {
			self.skip(self.partial.len());
			self.need_keyframe = true;
		}
		if self.need_keyframe && self.partial.is_empty() {
			if !fragment.keyframe {
				return None;
			}
			self.last = fragment.frame - 1;
		}
		for id in newest(self) + 1..=fragment.frame {
			self.partial.push(Partial::new(id, now));
		}
		let at = self
			.partial
			.iter()
			.position(|partial| partial.id == fragment.frame)?;
		for before in &mut self.partial[..at] {
			before.over.get_or_insert(now);
		}
		let partial = &mut self.partial[at];
		if partial.received.is_empty() {
			partial.received = vec![false; count];
			partial.data = vec![0; count * wire::MAX_FRAGMENT];
			partial.repairs = vec![Vec::new(); wire::repairs(count)];
		}
		partial.heard = now;
		partial.keyframe |= fragment.keyframe;
		(partial.received.len() == count).then_some(at)
	}

	pub(super) fn push(&mut self, fragment: &wire::Fragment, now: Instant) {
		let Some(at) = self.frame(fragment, now) else {
			return;
		};
		let partial = &mut self.partial[at];
		let index = usize::from(fragment.index);
		if partial.received[index] {
			return;
		}
		let start = index * wire::MAX_FRAGMENT;
		partial.data[start..start + fragment.data.len()].copy_from_slice(fragment.data);
		partial.received[index] = true;
		partial.got += 1;
		self.resent += u32::from(partial.asks > 0);
		if index + 1 == partial.received.len() {
			partial.len = start + fragment.data.len();
		}
		partial.complete(index % partial.repairs.len());
	}

	pub(super) fn repair(&mut self, repair: &wire::Fragment, now: Instant) {
		let Some(at) = self.frame(repair, now) else {
			return;
		};
		let partial = &mut self.partial[at];
		let group = usize::from(repair.index);
		// Repairs go last.
		partial.over.get_or_insert(now);
		partial.repairs[group] = repair.data.to_vec();
		partial.len =
			(usize::from(repair.count) - 1) * wire::MAX_FRAGMENT + repair.timestamp as usize;
		partial.complete(group);
	}

	/// The next frame to decode, once it is whole.
	pub(super) fn next(&mut self) -> Option<(Vec<u8>, bool)> {
		// A whole keyframe needs nothing from before it.
		if let Some(key) = self
			.partial
			.iter()
			.rposition(|partial| partial.keyframe && partial.whole())
		{
			self.skip(key);
		}
		if !self.partial.first()?.whole() {
			return None;
		}
		let Partial {
			id,
			keyframe,
			mut data,
			len,
			..
		} = self.partial.remove(0);
		self.last = id;
		self.need_keyframe = false;
		data.truncate(len);
		Some((data, keyframe))
	}

	/// Asks for what got lost, as [`wire::RESEND`] payloads, and gives up the frames whose
	/// fragments did not come again in time, `trip` being the round trip.
	pub(super) fn chase(&mut self, now: Instant, trip: Duration) -> Vec<Vec<u8>> {
		let answer = trip * 5 / 4 + RESEND_MARGIN;
		let mut requests = Vec::new();
		let mut lost = None;
		for (at, partial) in self.partial.iter_mut().enumerate() {
			let due = match (partial.asked, partial.over) {
				(Some(asked), _) => asked + answer,
				(None, Some(over)) => over + REORDER,
				(None, None) => partial.heard + QUIET,
			};
			if partial.whole() || now < due.min(partial.started + FRAME_WAIT) {
				continue;
			}
			let missing = (0u16..)
				.zip(&partial.received)
				.filter_map(|(index, received)| (!received).then_some(index))
				.collect::<Vec<_>>();
			let ask = partial.asks < ASKS
				&& missing.len() <= wire::MAX_RESEND
				&& now.duration_since(partial.started) < FRAME_WAIT;
			if ask {
				requests.push(wire::resend(partial.id, &missing));
				(partial.asked, partial.asks) = (Some(now), partial.asks + 1);
				self.asked = self.asked.max(partial.id);
			}
			if !ask || self.unanswered >= UNANSWERED {
				lost = Some(at);
				break;
			}
		}
		if let Some(at) = lost {
			self.unanswered += u32::from(self.partial[at].asks > 0);
			self.skip(at + 1);
			self.lose();
		}
		requests
	}
}

impl Partial {
	/// Makes up for a missing fragment of `group` if it is the only one.
	fn complete(&mut self, group: usize) {
		let members = (group..self.received.len()).step_by(self.repairs.len());
		let mut missing = members.clone().filter(|index| !self.received[*index]);
		if let (Some(lost), None, false) = (
			missing.next(),
			missing.next(),
			self.repairs[group].is_empty(),
		) {
			let mut found = std::mem::take(&mut self.repairs[group]);
			let place = |index: usize| index * wire::MAX_FRAGMENT..(index + 1) * wire::MAX_FRAGMENT;
			for other in members.filter(|index| *index != lost) {
				wire::combine(&mut found, &self.data[place(other)]);
			}
			self.data[place(lost)][..found.len()].copy_from_slice(&found);
			self.received[lost] = true;
			self.got += 1;
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_session_sums_up_its_round_trips_and_pictures() {
		let mut seen = Seen::new();
		assert_eq!(seen.summary(0.004), None);
		seen.began -= Duration::from_secs(10);
		seen.pictures = 600;
		seen.keyframes = 2;
		(seen.resent, seen.given_up) = (7, 1);
		seen.loss = 15;
		seen.screen = (2560, 1440);
		seen.hardware = true;
		for rtt in [0, 30, 10, 20, 90, 25] {
			seen.rtt(rtt);
		}
		assert_eq!(
			seen.summary(0.004).as_deref(),
			Some(
				"viewed 10 s of 2560x1440: 600 pictures (60 a second), round trip 10/25/30 ms (low/median/95%), decode 4.0 ms (graphics card), 2 keyframes asked, 7 fragments resent, 1 pictures given up, loss up to 1.5%"
			)
		);
	}

	/// Fragments of frame `id` with `size` bytes, each byte its frame id.
	fn fragments(id: u32, size: usize, keyframe: bool) -> (Vec<u8>, Vec<Vec<u8>>) {
		let data = vec![id as u8; size];
		let count = size.div_ceil(wire::MAX_FRAGMENT);
		let payloads = data
			.chunks(wire::MAX_FRAGMENT)
			.enumerate()
			.map(|(index, chunk)| {
				let mut out = [0; wire::MAX_PAYLOAD];
				let len = wire::Fragment {
					frame: id,
					index: index as u16,
					count: count as u16,
					keyframe,
					timestamp: id.wrapping_mul(1500),
					data: chunk,
				}
				.write(&mut out);
				out[..len].to_vec()
			})
			.collect();
		(data, payloads)
	}

	fn feed(frames: &mut Reassembly, payloads: &[Vec<u8>], now: Instant) -> Vec<(Vec<u8>, bool)> {
		let mut out = Vec::new();
		for payload in payloads {
			frames.push(&wire::Fragment::read(payload).unwrap(), now);
			out.extend(std::iter::from_fn(|| frames.next()));
		}
		out
	}

	const TRIP: Duration = Duration::from_millis(16);

	#[test]
	fn lost_fragments_are_asked_for_and_the_frames_after_them_wait() {
		let now = Instant::now();
		let ms = |ms| now + Duration::from_millis(ms);
		let mut frames = Reassembly::default();
		let (key, mut payloads) = fragments(1, 3 * wire::MAX_FRAGMENT + 10, true);
		// Out of order and duplicated fragments still make one frame.
		payloads.swap(0, 3);
		payloads.push(payloads[1].clone());
		assert_eq!(feed(&mut frames, &payloads, now), [(key, true)]);
		assert!(!frames.need_keyframe && frames.chase(ms(50), TRIP).is_empty());

		// Frame 2 loses two of its fragments, 3 all of them, and 4 and 5 arrive.
		let (second, lossy) = fragments(2, 4 * wire::MAX_FRAGMENT, false);
		let (third, whole) = fragments(3, 900, false);
		let (fourth, after) = fragments(4, 500, false);
		assert!(feed(&mut frames, &lossy[1..3], now).is_empty());
		assert!(
			frames.chase(ms(3), TRIP).is_empty(),
			"the rest may be coming"
		);
		assert!(feed(&mut frames, &after, ms(4)).is_empty());
		assert!(frames.chase(ms(5), TRIP).is_empty(), "or was overtaken");
		assert_eq!(
			frames.chase(ms(6), TRIP),
			[wire::resend(2, &[0, 3]), wire::resend(3, &[])]
		);
		assert!(frames.chase(ms(20), TRIP).is_empty(), "asked once");
		assert!(feed(&mut frames, &whole, ms(22)).is_empty());
		assert!(feed(&mut frames, &lossy[..1], ms(22)).is_empty());
		// One of them got lost again: asked for once more, then all come out in order.
		assert_eq!(frames.chase(ms(34), TRIP), [wire::resend(2, &[3])]);
		assert_eq!(
			feed(&mut frames, &lossy[3..], ms(51)),
			[(second, false), (third, false), (fourth, false)]
		);
		assert_eq!((frames.resent, frames.given_up), (3, 0));
		assert!(!frames.need_keyframe && frames.partial.is_empty());

		// The end of a picture got lost and the screen is still.
		let (_, payloads) = fragments(5, 2 * wire::MAX_FRAGMENT, false);
		feed(&mut frames, &payloads[..1], ms(100));
		assert!(frames.chase(ms(109), TRIP).is_empty());
		assert_eq!(frames.chase(ms(110), TRIP), [wire::resend(5, &[1])]);
	}

	#[test]
	fn a_frame_that_does_not_come_again_is_given_up_for_a_keyframe() {
		let now = Instant::now();
		let ms = |ms| now + Duration::from_millis(ms);
		let mut frames = Reassembly::default();
		feed(&mut frames, &fragments(1, 50, true).1, now);
		let (_, lossy) = fragments(2, 2 * wire::MAX_FRAGMENT, false);
		feed(&mut frames, &lossy[..1], now);
		feed(&mut frames, &fragments(3, 500, false).1, now);
		// Two asks of a round trip each, well within the longest wait.
		assert_eq!(frames.chase(ms(2), TRIP).len(), 1);
		assert_eq!(frames.chase(ms(30), TRIP).len(), 1);
		assert!(!frames.need_keyframe);
		assert!(frames.chase(ms(58), TRIP).is_empty());
		assert!(frames.wants_keyframe() && frames.given_up == 1);
		// Late fragments and predicted frames are no use now.
		assert!(feed(&mut frames, &lossy, ms(60)).is_empty());
		assert!(feed(&mut frames, &fragments(4, 500, false).1, ms(60)).is_empty());
		assert!(frames.wants_keyframe());
		// A keyframe on its way is no reason to ask for another, and is worth asking again.
		let (key, payloads) = fragments(6, 2 * wire::MAX_FRAGMENT, true);
		let (after, next) = fragments(7, 90, false);
		assert!(feed(&mut frames, &payloads[..1], ms(70)).is_empty());
		assert!(feed(&mut frames, &next, ms(70)).is_empty());
		assert!(!frames.wants_keyframe());
		assert_eq!(frames.chase(ms(72), TRIP), [wire::resend(6, &[1])]);
		assert_eq!(
			feed(&mut frames, &payloads[1..], ms(90)),
			[(key, true), (after, false)]
		);
		// A long round trip ends at the longest wait.
		feed(&mut frames, &fragments(9, 50, false).1, ms(100));
		let trip = Duration::from_millis(400);
		assert_eq!(frames.chase(ms(102), trip), [wire::resend(8, &[])]);
		assert!(frames.chase(ms(249), trip).is_empty() && !frames.need_keyframe);
		assert!(frames.chase(ms(250), trip).is_empty() && frames.need_keyframe);
	}

	#[test]
	fn a_host_that_never_resends_is_not_waited_for() {
		let now = Instant::now();
		let mut frames = Reassembly::default();
		let mut at = now;
		let mut waits = Vec::new();
		for id in 0..5 {
			feed(&mut frames, &fragments(id * 3 + 1, 50, true).1, at);
			feed(&mut frames, &fragments(id * 3 + 3, 50, false).1, at);
			let lost = at;
			while !frames.need_keyframe {
				at += Duration::from_millis(1);
				frames.chase(at, TRIP);
			}
			waits.push(at.duration_since(lost).as_millis());
		}
		assert_eq!(waits, [58, 58, 58, 2, 2]);
		// It still asks, and one answer is enough to wait again.
		feed(&mut frames, &fragments(14, 50, false).1, at);
		assert_eq!(frames.unanswered, 0);
	}

	#[test]
	fn a_lost_fragment_is_made_up_for() {
		let now = Instant::now();
		for count in [1, 2, 8, 9, 40] {
			// Every byte different from its neighbours, and a short last fragment.
			let data = (0..count * wire::MAX_FRAGMENT - 100)
				.map(|at| (at * 31 % 251) as u8)
				.collect::<Vec<_>>();
			let groups = wire::repairs(count);
			let mut sums = vec![vec![0; wire::MAX_FRAGMENT]; groups];
			for (index, chunk) in data.chunks(wire::MAX_FRAGMENT).enumerate() {
				wire::combine(&mut sums[index % groups], chunk);
			}
			let part = |index: usize, data: &[u8], timestamp: usize| {
				let mut out = [0; wire::MAX_PAYLOAD];
				let len = wire::Fragment {
					frame: 1,
					index: index as u16,
					count: count as u16,
					keyframe: true,
					timestamp: timestamp as u32,
					data,
				}
				.write(&mut out);
				out[..len].to_vec()
			};
			// `lost` neighbours at `from` never arrive.
			let receive = |from: usize, lost: usize| {
				let mut frames = Reassembly::default();
				let mut got = None;
				let mut next = |frames: &mut Reassembly| got = got.take().or(frames.next());
				for (index, chunk) in data.chunks(wire::MAX_FRAGMENT).enumerate() {
					if !(from..from + lost).contains(&index) {
						let sent = part(index, chunk, 0);
						frames.push(&wire::Fragment::read(&sent).unwrap(), now);
						next(&mut frames);
					}
				}
				let last = wire::MAX_FRAGMENT - 100;
				for (index, sum) in sums.iter().enumerate() {
					let sent = part(index, if count == 1 { &sum[..last] } else { sum }, last);
					let repair = wire::Fragment::read_repair(&sent).unwrap();
					frames.repair(&repair, now);
					next(&mut frames);
				}
				got
			};
			for from in 0..count {
				let lost = groups.min(count - from);
				assert!(
					receive(from, lost) == Some((data.clone(), true)),
					"{count} {from}"
				);
			}
			assert!(count <= groups || receive(0, groups + 1).is_none());
		}
	}

	#[test]
	fn reassembly_bounds_frames_in_flight() {
		let now = Instant::now();
		let mut frames = Reassembly::default();
		for id in 1..=40 {
			let (_, payloads) = fragments(id, 2 * wire::MAX_FRAGMENT, true);
			feed(&mut frames, &payloads[..1], now);
			assert!(frames.partial.len() <= MAX_PARTIAL);
		}
		// A count disagreeing with the frame's first fragment is refused.
		let (_, payloads) = fragments(40, 3 * wire::MAX_FRAGMENT, true);
		assert!(feed(&mut frames, &payloads, now).is_empty());
		// So are frames from nowhere, and more bytes than two of the largest pictures.
		let largest = wire::MAX_FRAGMENTS * wire::MAX_FRAGMENT;
		for id in [41, 42, 43, u32::MAX, u32::MAX - 1] {
			let (_, payloads) = fragments(id, largest, true);
			feed(&mut frames, &payloads[..1], now);
			let held: usize = frames.partial.iter().map(|held| held.data.len()).sum();
			assert!(held <= 2 * largest && frames.partial.len() <= MAX_PARTIAL);
		}
	}

	#[test]
	fn viewer_waits_for_the_host_then_follows_its_state_and_sends_input() {
		let runtime = tokio::runtime::Builder::new_multi_thread()
			.worker_threads(2)
			.enable_all()
			.build()
			.unwrap();
		runtime.block_on(async {
			let (mut host, viewer) = super::super::tests::pair(90).await;
			let viewer = Viewer::start(viewer, &tokio::runtime::Handle::current(), || {}).unwrap();
			// Before the host's first state: not started, and input goes nowhere.
			viewer.send(&[Input::Wheel { dx: 0, dy: 120 }]);
			assert!(!viewer.status().started);
			let state = wire::State {
				permission: Some(Permission::Full),
				paused: false,
				taken: false,
				refused_own: true,
				refused_elevated: false,
				refused_power: false,
				audio: true,
				relative_mouse: false,
				pointer_shown: false,
				screen: (2560, 1080),
				stream: (1920, 1080),
				content: [0, 135, 1920, 810],
			};
			host.shared.send(wire::STATE, &state.encode()).await;
			let deadline = Instant::now() + Duration::from_secs(5);
			while !viewer.status().started {
				assert!(Instant::now() < deadline);
				tokio::time::sleep(Duration::from_millis(5)).await;
			}
			let status = viewer.status();
			assert_eq!(status.permission, Some(Permission::Full));
			assert_eq!((status.refused_own, status.refused_elevated), (1, 0));
			assert_eq!(status.screen, (2560, 1080));
			assert_eq!(status.content, [0.0, 0.125, 1.0, 0.75]);

			let key = Input::Key {
				scan: 0x1e,
				extended: false,
				down: true,
			};
			viewer.send(&[key]);
			viewer.held(&[(0x1e, false)], &[]);
			let inbox = host.inbox.as_mut().unwrap();
			let mut order = wire::Order::default();
			let mut applied = Vec::new();
			let mut held = None;
			while held.is_none() {
				let (kind, payload) = tokio::time::timeout(Duration::from_secs(5), inbox.recv())
					.await
					.unwrap()
					.unwrap();
				match kind {
					wire::INPUT => {
						let (first, batches) = wire::read_batches(&payload).unwrap();
						for (offset, inputs) in batches.into_iter().enumerate() {
							if order.take(first + offset as u32) {
								applied.extend(inputs);
							}
						}
					}
					wire::HELD => held = wire::Held::read(&payload),
					_ => {}
				}
			}
			// The pre-start wheel never left; the key arrived once despite its duplicate.
			assert_eq!(applied, [key]);
			assert_eq!(held.unwrap().keys, [(0x1e, false)]);
			viewer.end();
			assert_eq!(viewer.status().ended, Some(End::ByViewer));
			let deadline = Instant::now() + Duration::from_secs(5);
			while host.ended() != Some(End::ByViewer) {
				assert!(Instant::now() < deadline);
				tokio::time::sleep(Duration::from_millis(5)).await;
			}
		});
	}
}
