//! The controlled PC: captures its primary display, sends video and system audio, and injects
//! the viewer's input while the permission allows it.
use super::{End, Input, Link, MouseButton, Permission, Shared, stopped, wire};
use crate::screen::{AudioChunk, EncodedFrame, Settings, SourceId, Worker};
use opus2::{Application, Bitrate, Channels, Encoder};
use platform::peer_cursor::{PeerCursor, Shape};
use platform::remote_input::{Helper, Injector, ScreenRect, cursor_hidden};
use std::sync::{
	Arc,
	atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering},
};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HostConfig {
	/// `None` turns remote control off, which ends the session.
	pub permission: Option<Permission>,
	pub paused: bool,
	pub audio: bool,
	/// Counts per inch of this PC's own mouse, for the viewer to match its own to.
	pub dpi: Option<u16>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct HostStatus {
	pub connected: bool,
	pub ended: Option<End>,
	pub rtt_ms: u32,
	pub kbps: u32,
	/// The viewer is in another window and controls nothing for now.
	pub away: bool,
	/// The administrator helper replays the input (from the moment it is handed over).
	pub admin: bool,
}

const START_BITRATE: u32 = 8_000_000;
const MIN_BITRATE: u32 = 1_000_000;
/// Largest picture sent: the host's own pixels up to this count (3440x1440), so text and
/// edges reach the viewer as they look on the host; a bigger display scales to fit it.
const MAX_STREAM_PIXELS: u64 = 3440 * 1440;
/// Round trip above the link's quietest one: packets are queuing in a router, so the rate
/// stops growing, and comes down before the queue turns into delay.
const QUEUE_HOLD_MS: u32 = 15;
const QUEUE_CUT_MS: u32 = 40;
/// Pictures per second at first, and once the viewer says it keeps up, when this display shows
/// more than [`FAST_DISPLAY`] itself.
const PACE: u32 = 60;
const FAST_PACE: u32 = 120;
const FAST_DISPLAY: u32 = 90;
const AUDIO_BITRATE: i32 = 96_000;
/// 20 ms of 48 kHz stereo.
const AUDIO_FRAME: usize = 960 * 2;
/// System audio waiting for a whole Opus frame; more than this is old and dropped.
const MAX_AUDIO_PENDING: usize = AUDIO_FRAME * 10;
/// Fragments sent back to back before pacing yields for a millisecond: a 12 Mbps 60 fps
/// picture goes in one burst, a keyframe spread over a few milliseconds.
const BURST: usize = 32;
/// Cursor-capture checks; state also goes out every fifth tick.
const TICK: Duration = Duration::from_millis(100);
const STATE_TICKS: u32 = 5;
/// Keyframe requests honoured at most this often (the viewer asks at most every 300 ms).
const KEYFRAME_SPACING: Duration = Duration::from_millis(200);
/// Queued injector commands; inputs leave room for releases.
const COMMANDS: usize = 256;
const RESERVED_COMMANDS: usize = 16;

enum Command {
	Apply(Vec<Input>, bool, bool),
	Sync(Vec<(u16, bool)>, Vec<MouseButton>, bool, bool),
	ReleaseAll,
	Screen(ScreenRect),
	Helper(Option<Helper>),
	WatchKeys([Option<(u16, bool)>; 2]),
	/// The picture of the controller's own pointer.
	Pointer(Shape),
}

pub struct Host {
	link: Link,
	config: watch::Sender<HostConfig>,
	kbps: Arc<AtomicU32>,
	hand: Hand,
	/// The input thread's queue; it does not keep that thread alive.
	inject: mpsc::WeakSender<Command>,
	/// The administrator helper runs; the input thread clears it when it is gone.
	admin: Arc<AtomicBool>,
	away: Arc<AtomicBool>,
}

/// The host taking its PC back while a key is held: the controller's input is ignored and
/// everything it held is let go, until the key is released. The keyboard hook holds a clone.
#[derive(Clone)]
pub struct Hand(Arc<watch::Sender<bool>>);

impl Hand {
	pub fn hold(&self, held: bool) {
		self.0
			.send_if_modified(|now| std::mem::replace(now, held) != held);
	}
}

/// How this PC's pointer stands, which decides how the viewer's moves.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Pointer {
	hidden: bool,
	/// A game holds it in place while the viewer drags.
	pinned: bool,
}

/// Refusals the injector noted, reported in the next state.
const REFUSED_OWN: u8 = 1;
const REFUSED_ELEVATED: u8 = 2;

impl Host {
	/// Starts capture and the session on `link`. `wake` runs when the session ends. Tasks run
	/// on the link's own media thread, so `runtime` is unused.
	pub fn start(
		mut link: Link,
		config: HostConfig,
		_runtime: &tokio::runtime::Handle,
		wake: impl Fn() + Send + Sync + 'static,
	) -> Result<Self, &'static str> {
		let shared = link.shared.clone();
		shared.set_wake(Arc::new(wake));
		if shared.ended().is_some() {
			return Err("The other PC already ended remote control");
		}
		if config.permission.is_none() {
			shared.finish(End::ByHost, Some(wire::BYE_ENDED));
			return Err("Remote control is turned off");
		}
		let kbps = Arc::new(AtomicU32::new(0));
		let hand = Hand(Arc::new(watch::channel(false).0));
		let admin = Arc::new(AtomicBool::new(false));
		let away = Arc::new(AtomicBool::new(false));
		match launch(
			&mut link,
			config,
			kbps.clone(),
			&hand,
			admin.clone(),
			away.clone(),
		) {
			Ok((config, inject)) => Ok(Self {
				link,
				config,
				kbps,
				hand,
				inject,
				admin,
				away,
			}),
			Err(error) => {
				shared.finish(End::Failed(error), Some(wire::BYE_FAILED));
				Err(error)
			}
		}
	}

	pub fn set(&self, config: HostConfig) {
		if config.permission.is_none() {
			self.end();
		} else {
			self.config.send_replace(config);
		}
	}

	pub fn status(&self) -> HostStatus {
		let shared = &self.link.shared;
		HostStatus {
			connected: shared.connected(),
			ended: shared.ended(),
			rtt_ms: shared.rtt(),
			kbps: self.kbps.load(Ordering::Relaxed),
			away: self.away.load(Ordering::Relaxed),
			admin: self.admin.load(Ordering::Relaxed),
		}
	}

	/// Sends the input through the administrator helper from now on, or (`None`) no longer. The
	/// helper ends with the session; false when that already ended (the helper closes then too).
	pub fn use_helper(&self, helper: Option<Helper>) -> bool {
		// Set first: the input thread clears it once it loses the helper, which may be soon.
		let running = helper.is_some();
		self.admin.store(running, Ordering::Relaxed);
		let sent = self.order(Command::Helper(helper));
		if !sent {
			self.admin.store(false, Ordering::Relaxed);
		}
		sent
	}

	/// The host's pause and take-over keys, which the helper catches while a program running as
	/// administrator has focus.
	pub fn watch_keys(&self, keys: [Option<(u16, bool)>; 2]) -> bool {
		self.order(Command::WatchKeys(keys))
	}

	fn order(&self, command: Command) -> bool {
		self.inject
			.upgrade()
			.is_some_and(|inject| inject.try_send(command).is_ok())
	}

	pub fn end(&self) {
		self.link.shared.finish(End::ByHost, Some(wire::BYE_ENDED));
	}

	pub fn hand(&self) -> Hand {
		self.hand.clone()
	}
}

fn launch(
	link: &mut Link,
	config: HostConfig,
	kbps: Arc<AtomicU32>,
	hand: &Hand,
	admin: Arc<AtomicBool>,
	away: Arc<AtomicBool>,
) -> Result<(watch::Sender<HostConfig>, mpsc::WeakSender<Command>), &'static str> {
	let shared = link.shared.clone();
	let mut inbox = link
		.inbox
		.take()
		.ok_or("Remote control link already in use")?;
	// Anything the viewer sent during setup is stale.
	while inbox.try_recv().is_ok() {}
	let display = Display::primary()?;
	let screen = display
		.size()
		.ok_or("The primary display size is unavailable")?;
	let stream = stream_size(screen);
	let settings = Settings {
		source: display.source(),
		width: stream.0,
		height: stream.1,
		fps: FAST_PACE,
		// The controller sees this PC's own cursor beside theirs.
		cursor: true,
		audio: true,
	};
	let (worker, mut video) = Worker::start(settings, || {})?;
	// No call encryption gates this capture; the link is already secure.
	video.ready.store(true, Ordering::Release);
	video.pace.store(PACE, Ordering::Release);
	let max_bitrate = ceiling(stream, PACE);
	video
		.bitrate
		.store(START_BITRATE.min(max_bitrate), Ordering::Release);

	let (inject, commands) = mpsc::channel(COMMANDS);
	let rect = rect(screen);
	let refused = Arc::new(AtomicU8::new(0));
	let (taken, noted) = (hand.0.subscribe(), refused.clone());
	let (pointer, moved) = watch::channel(Pointer {
		hidden: game_is_theirs(),
		pinned: false,
	});
	std::thread::Builder::new()
		.name("remote-input".into())
		.spawn(move || inject_loop(rect, commands, &taken, &noted, &admin, &pointer))
		.map_err(|_| "Remote control input could not start")?;

	let audio = Arc::new(AtomicBool::new(config.audio));
	let (config_send, configs) = watch::channel(config);
	let runtime = shared.runtime.clone();
	runtime.spawn(send_video(shared.clone(), video.frames));
	if let Some(chunks) = video.audio.take() {
		runtime.spawn(send_audio(shared.clone(), chunks, audio.clone()));
	}
	let weak = inject.downgrade();
	let pointer = *moved.borrow();
	let control = Control {
		shared,
		inject,
		config,
		order: wire::Order::default(),
		keyframe: video.keyframe,
		bitrate: video.bitrate,
		max_bitrate,
		pace: video.pace,
		fast: display
			.refresh()
			.is_some_and(|hertz| hertz >= FAST_DISPLAY)
			.then(|| ceiling(stream, FAST_PACE)),
		away,
		audio,
		display,
		screen,
		stream,
		pointer,
		moved,
		keyframe_at: Instant::now(),
		kbps,
		measured: (Instant::now(), 0),
		quietest_rtt: u32::MAX,
		taken: hand.0.subscribe(),
		refused,
		report: 0,
		pieces: wire::PointerPieces::default(),
	};
	runtime.spawn(control.run(inbox, configs, worker));
	Ok((config_send, weak))
}

fn rect(screen: (u32, u32)) -> ScreenRect {
	// The primary display's top-left corner is the virtual desktop's origin.
	ScreenRect {
		x: 0,
		y: 0,
		width: screen.0 as i32,
		height: screen.1 as i32,
	}
}

/// A game hides this PC's cursor and this PC's own hand is not playing it: the controller's
/// mouse goes there as motion. While this PC's own hand plays, the controller's mouse stays
/// free on their PC.
fn game_is_theirs() -> bool {
	cursor_hidden() && !platform::peer_cursor::host_hand(true)
}

/// Owns the injector on its own MMCSS thread, so a game's load cannot delay input; dropping
/// it at the end releases everything still held and closes the administrator helper. Input
/// still queued when the host takes its PC back is dropped.
fn inject_loop(
	rect: ScreenRect,
	mut commands: mpsc::Receiver<Command>,
	taken: &watch::Receiver<bool>,
	refused: &AtomicU8,
	admin: &AtomicBool,
	pointer: &watch::Sender<Pointer>,
) {
	let _resolution = crate::timer::Resolution::acquire();
	let mut injector = Injector::new(rect);
	// The controller's own pointer, beside this PC's, and the hook that keeps this PC's own
	// mouse apart from it; gone with the session.
	let mut peer = PeerCursor::start();
	loop {
		let command = if injector.restoring() {
			// This PC's cursor goes back soon after the controller's click.
			match commands.try_recv() {
				Ok(command) => command,
				Err(mpsc::error::TryRecvError::Empty) => {
					std::thread::sleep(Duration::from_millis(4));
					injector.settle();
					if let Some(peer) = &mut peer {
						peer.place(injector.peer().filter(|_| !*taken.borrow()));
					}
					continue;
				}
				Err(mpsc::error::TryRecvError::Disconnected) => break,
			}
		} else {
			match commands.blocking_recv() {
				Some(command) => command,
				None => break,
			}
		};
		let helper = injector.helper_running();
		match command {
			Command::Apply(..) | Command::Sync(..) if *taken.borrow() => {}
			Command::Apply(inputs, keyboard, mouse) => {
				for input in inputs {
					injector.apply(input, keyboard, mouse);
				}
			}
			Command::Sync(keys, buttons, keyboard, mouse) => {
				injector.sync_held(&keys, &buttons, keyboard, mouse);
			}
			Command::ReleaseAll => injector.release_all(),
			Command::Screen(rect) => injector.set_screen(rect),
			Command::Helper(helper) => {
				injector.use_helper(helper);
				continue;
			}
			Command::WatchKeys(keys) => injector.watch_keys(keys),
			Command::Pointer(shape) => {
				if let Some(peer) = &mut peer {
					peer.reshape(shape);
				}
			}
		}
		injector.settle();
		if let Some(peer) = &mut peer {
			peer.place(injector.peer().filter(|_| !*taken.borrow()));
		}
		let now = Pointer {
			hidden: game_is_theirs(),
			pinned: injector.pointer_pinned(),
		};
		pointer.send_if_modified(|before| std::mem::replace(before, now) != now);
		let noted = injector.take_refused();
		let bits =
			(u8::from(noted.own) * REFUSED_OWN) | (u8::from(noted.elevated) * REFUSED_ELEVATED);
		if bits != 0 {
			refused.fetch_or(bits, Ordering::Relaxed);
		}
		// A write to the helper failed: it is gone.
		if helper && !injector.helper_running() {
			admin.store(false, Ordering::Relaxed);
		}
	}
	admin.store(false, Ordering::Relaxed);
	let (seen, missed) = platform::peer_cursor::own_presses();
	if peer.is_some() && seen + missed > 0 {
		client_core::journal::note(
			"remote",
			format!("this PC's own mouse: {seen} presses seen by the hook, {missed} it missed"),
		);
	}
}

struct Control {
	shared: Arc<Shared>,
	inject: mpsc::Sender<Command>,
	config: HostConfig,
	order: wire::Order,
	keyframe: Arc<AtomicBool>,
	bitrate: Arc<AtomicU32>,
	max_bitrate: u32,
	pace: Arc<AtomicU32>,
	/// The bit rate for [`FAST_PACE`], until it was tried.
	fast: Option<u32>,
	away: Arc<AtomicBool>,
	audio: Arc<AtomicBool>,
	display: Display,
	screen: (u32, u32),
	stream: (u32, u32),
	pointer: Pointer,
	/// The same as the input thread sees it, at once.
	moved: watch::Receiver<Pointer>,
	keyframe_at: Instant,
	kbps: Arc<AtomicU32>,
	measured: (Instant, u64),
	/// The lowest round trip seen, in milliseconds: the link with nothing queued.
	quietest_rtt: u32,
	/// The host holds its take-over key.
	taken: watch::Receiver<bool>,
	/// Refusals noted by the injector since the last look.
	refused: Arc<AtomicU8>,
	/// Refusals going out with the next state.
	report: u8,
	/// The controller's pointer picture, coming in.
	pieces: wire::PointerPieces,
}

impl Control {
	async fn run(
		mut self,
		mut inbox: mpsc::Receiver<super::Packet>,
		mut configs: watch::Receiver<HostConfig>,
		worker: Worker,
	) {
		let mut stop = self.shared.stop.subscribe();
		let mut tick = tokio::time::interval(TICK);
		tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
		let mut ticks = 0u32;
		self.send_state().await;
		loop {
			tokio::select! {
				() = stopped(&mut stop) => break,
				packet = inbox.recv() => match packet {
					Some((kind, payload)) => self.handle(kind, &payload),
					None => break,
				},
				changed = configs.changed() => {
					if changed.is_err() {
						break;
					}
					let config = *configs.borrow_and_update();
					self.configure(config);
					self.send_state().await;
				}
				changed = self.taken.changed() => {
					if changed.is_err() {
						break;
					}
					if *self.taken.borrow_and_update() {
						self.command(Command::ReleaseAll, true);
					}
					self.send_state().await;
				}
				changed = self.moved.changed() => {
					if changed.is_err() {
						break;
					}
					self.pointer = *self.moved.borrow_and_update();
					// The viewer's pointer waits for it: twice, in case one gets lost.
					self.send_state().await;
					self.send_state().await;
				}
				_ = tick.tick() => {
					ticks = ticks.wrapping_add(1);
					// The input thread looks only while there is input.
					let hidden = game_is_theirs();
					self.report |= self.refused.swap(0, Ordering::Relaxed);
					let mut changed = hidden != self.pointer.hidden || self.report != 0;
					self.pointer.hidden = hidden;
					if ticks.is_multiple_of(STATE_TICKS) {
						if let Some(result) = worker.result() {
							let reason = result.err().unwrap_or("Screen capture stopped");
							self.shared.finish(End::Failed(reason), Some(wire::BYE_FAILED));
							break;
						}
						self.refresh_display();
						self.measure();
						changed = true;
					}
					if changed {
						self.send_state().await;
					}
				}
			}
		}
		// Dropping the worker stops capture; dropping `inject` releases every held input.
	}

	fn allowed(&self) -> (bool, bool) {
		match (
			self.config.paused || *self.taken.borrow() || self.away.load(Ordering::Relaxed),
			self.config.permission,
		) {
			(false, Some(permission)) => (permission.keyboard(), permission.mouse()),
			_ => (false, false),
		}
	}

	fn command(&self, command: Command, control: bool) {
		// Inputs never fill the queue: a release must always fit.
		if control || self.inject.capacity() > RESERVED_COMMANDS {
			let _ = self.inject.try_send(command);
		}
	}

	fn handle(&mut self, kind: u8, payload: &[u8]) {
		let (keyboard, mouse) = self.allowed();
		match kind {
			wire::INPUT => {
				let Some((first, batches)) = wire::read_batches(payload) else {
					return;
				};
				for (offset, inputs) in batches.into_iter().enumerate() {
					if self.order.take(first.saturating_add(offset as u32)) && (keyboard || mouse) {
						self.command(Command::Apply(inputs, keyboard, mouse), false);
					}
				}
			}
			wire::HELD => {
				if let Some(held) = wire::Held::read(payload)
					&& self.order.held(held.sequence)
					&& (keyboard || mouse)
				{
					self.command(
						Command::Sync(held.keys, held.buttons, keyboard, mouse),
						false,
					);
				}
			}
			wire::VIEW => {
				let Some(flags) = wire::Reader(payload).u8() else {
					return;
				};
				let away = flags & wire::VIEW_AWAY != 0;
				if self.away.swap(away, Ordering::Relaxed) != away {
					self.command(Command::ReleaseAll, true);
					self.shared.wake();
				}
				if flags & wire::VIEW_FAST == 0 {
					self.pace.fetch_min(PACE, Ordering::AcqRel);
				} else if let Some(bitrate) = self.fast.take() {
					self.max_bitrate = bitrate;
					self.pace.store(FAST_PACE, Ordering::Release);
				}
			}
			wire::POINTER => {
				if let Some(shape) = self.pieces.take(payload) {
					self.command(Command::Pointer(shape), false);
				}
			}
			wire::KEYFRAME => {
				if self.keyframe_at.elapsed() >= KEYFRAME_SPACING {
					self.keyframe_at = Instant::now();
					self.keyframe.store(true, Ordering::Release);
				}
			}
			wire::LOSS => {
				if let Some(permille) = wire::Reader(payload).u16() {
					let rtt = self.shared.rtt();
					// Rises a little each report, so a slower route found later becomes the
					// new quiet level instead of reading as a queue for ever.
					self.quietest_rtt = self.quietest_rtt.saturating_add(1).min(rtt.max(1));
					let queue = rtt.saturating_sub(self.quietest_rtt);
					let rate = self.bitrate.load(Ordering::Acquire);
					self.bitrate.store(
						next_rate(rate, permille, queue).clamp(MIN_BITRATE, self.max_bitrate),
						Ordering::Release,
					);
				}
			}
			_ => {}
		}
	}

	fn configure(&mut self, config: HostConfig) {
		if config.permission != self.config.permission || config.paused != self.config.paused {
			self.command(Command::ReleaseAll, true);
		}
		self.audio.store(config.audio, Ordering::Release);
		self.config = config;
	}

	fn refresh_display(&mut self) {
		if let Some(screen) = self.display.size()
			&& screen != self.screen
		{
			self.screen = screen;
			self.command(Command::Screen(rect(screen)), true);
		}
	}

	fn measure(&mut self) {
		let (at, bytes) = self.measured;
		let sent = self.shared.sent.load(Ordering::Relaxed);
		let millis = at.elapsed().as_millis().max(1) as u64;
		self.kbps.store(
			(sent.saturating_sub(bytes) * 8 / millis).min(u64::from(u32::MAX)) as u32,
			Ordering::Relaxed,
		);
		self.measured = (Instant::now(), sent);
	}

	async fn send_state(&mut self) {
		let narrow = |value: u32| value.min(u32::from(u16::MAX)) as u16;
		let taken = *self.taken.borrow();
		let state = wire::State {
			permission: self.config.permission,
			// Viewers from before the take-over key show it as a pause.
			paused: self.config.paused || taken,
			taken,
			refused_own: self.report & REFUSED_OWN != 0,
			refused_elevated: self.report & REFUSED_ELEVATED != 0,
			audio: self.config.audio,
			relative_mouse: self.pointer.hidden || self.pointer.pinned,
			pointer_shown: self.pointer.pinned && !self.pointer.hidden,
			screen: (narrow(self.screen.0), narrow(self.screen.1)),
			stream: (narrow(self.stream.0), narrow(self.stream.1)),
			content: content(self.screen, self.stream).map(narrow),
		};
		self.report = 0;
		self.shared.send(wire::STATE, &state.encode()).await;
		let dpi = self.config.dpi.unwrap_or(0);
		self.shared.send(wire::MOUSE, &dpi.to_le_bytes()).await;
	}
}

/// The stream's size: the display's own, scaled down only past [`MAX_STREAM_PIXELS`] or the
/// encoder's 3840x2160, with even sides for 4:2:0.
fn stream_size(screen: (u32, u32)) -> (u32, u32) {
	let (width, height) = (f64::from(screen.0.max(2)), f64::from(screen.1.max(2)));
	let scale = (MAX_STREAM_PIXELS as f64 / (width * height))
		.sqrt()
		.min(3840.0 / width)
		.min(2160.0 / height)
		.min(1.0);
	let even = |side: f64| ((side * scale) as u32 & !1).max(2);
	(even(width), even(height))
}

/// Most bits a picture stream may use: about 0.16 bits a pixel at 60 pictures a second
/// (20 Mbps at 1080p, 35 at 1440p), less a picture at 120 where pictures differ less.
/// Congestion control finds what the link carries below it.
fn ceiling(stream: (u32, u32), fps: u32) -> u32 {
	let per_pixel = if fps > 60 { 0.11 } else { 0.16 };
	let bits = f64::from(stream.0) * f64::from(stream.1) * f64::from(fps) * per_pixel;
	(bits as u32).clamp(6_000_000, crate::screen::MAX_BITRATE)
}

/// The rate after a loss report: a quarter off for real loss or a growing queue, steady at a
/// little loss or a short queue, otherwise a tenth more.
fn next_rate(rate: u32, loss_permille: u16, queue_ms: u32) -> u32 {
	if loss_permille >= 31 || queue_ms >= QUEUE_CUT_MS {
		rate / 4 * 3
	} else if loss_permille >= 10 || queue_ms >= QUEUE_HOLD_MS {
		rate
	} else {
		rate / 10 * 11
	}
}

/// Where the encoder places the display inside the stream (x, y, width, height): scaled to
/// fit with its aspect ratio and centred, the rest letterboxed. Matches `screen::convert::fit`,
/// which both the CPU converter and the GPU video processor use.
fn content(screen: (u32, u32), stream: (u32, u32)) -> [u32; 4] {
	if screen.0 == 0 || screen.1 == 0 {
		return [0, 0, stream.0, stream.1];
	}
	let scale =
		(f64::from(stream.0) / f64::from(screen.0)).min(f64::from(stream.1) / f64::from(screen.1));
	let width = ((f64::from(screen.0) * scale).round() as u32).clamp(1, stream.0);
	let height = ((f64::from(screen.1) * scale).round() as u32).clamp(1, stream.1);
	[
		(stream.0 - width) / 2,
		(stream.1 - height) / 2,
		width,
		height,
	]
}

/// Fragments each access unit; big ones are paced so a keyframe never leaves as one burst.
async fn send_video(shared: Arc<Shared>, mut frames: mpsc::Receiver<EncodedFrame>) {
	let mut stop = shared.stop.subscribe();
	let mut payload = [0; wire::MAX_PAYLOAD];
	let mut repairs = Vec::new();
	let mut id = 0u32;
	loop {
		let frame = tokio::select! {
			() = stopped(&mut stop) => return,
			frame = frames.recv() => frame,
		};
		let Some(frame) = frame else { return };
		let count = frame.data.len().div_ceil(wire::MAX_FRAGMENT);
		if count == 0 || count > wire::MAX_FRAGMENTS {
			continue;
		}
		id = id.wrapping_add(1);
		let groups = wire::repairs(count);
		repairs.clear();
		repairs.resize(groups * wire::MAX_FRAGMENT, 0);
		let last = frame.data.len() - (count - 1) * wire::MAX_FRAGMENT;
		for (index, data) in frame.data.chunks(wire::MAX_FRAGMENT).enumerate() {
			let start = index % groups * wire::MAX_FRAGMENT;
			wire::combine(&mut repairs[start..start + wire::MAX_FRAGMENT], data);
			if index > 0 && index.is_multiple_of(BURST) {
				tokio::time::sleep(Duration::from_millis(1)).await;
				if *stop.borrow() {
					return;
				}
			}
			let len = wire::Fragment {
				frame: id,
				index: index as u16,
				count: count as u16,
				keyframe: frame.keyframe,
				timestamp: frame.timestamp,
				data,
			}
			.write(&mut payload);
			shared.send(wire::VIDEO, &payload[..len]).await;
		}
		// A lost fragment would stop the picture until a whole new one was asked for and came.
		for (index, data) in repairs.chunks(wire::MAX_FRAGMENT).enumerate() {
			let len = wire::Fragment {
				frame: id,
				index: index as u16,
				count: count as u16,
				keyframe: frame.keyframe,
				timestamp: last as u32,
				data: if count == 1 { &data[..last] } else { data },
			}
			.write(&mut payload);
			shared.send(wire::REPAIR, &payload[..len]).await;
		}
	}
}

/// System audio as 20 ms stereo Opus frames, while the host allows it.
async fn send_audio(
	shared: Arc<Shared>,
	mut chunks: mpsc::Receiver<AudioChunk>,
	enabled: Arc<AtomicBool>,
) {
	let Ok(mut encoder) = Encoder::new(48_000, Channels::Stereo, Application::LowDelay) else {
		return;
	};
	if encoder.set_bitrate(Bitrate::Bits(AUDIO_BITRATE)).is_err() {
		return;
	}
	let mut stop = shared.stop.subscribe();
	let mut pending: Vec<f32> =
		Vec::with_capacity(MAX_AUDIO_PENDING + crate::screen::MAX_AUDIO_SAMPLES);
	// Opus never exceeds the buffer it is given, which keeps every packet within a datagram.
	let mut packet = [0; 4 + 1000];
	let mut sequence = 0u32;
	loop {
		let chunk = tokio::select! {
			() = stopped(&mut stop) => return,
			chunk = chunks.recv() => chunk,
		};
		let Some(chunk) = chunk else { return };
		if !enabled.load(Ordering::Acquire) {
			pending.clear();
			continue;
		}
		let samples =
			&chunk.samples[..chunk.samples.len().min(crate::screen::MAX_AUDIO_SAMPLES) & !1];
		pending.extend_from_slice(samples);
		if pending.len() > MAX_AUDIO_PENDING {
			pending.drain(..pending.len() - AUDIO_FRAME);
		}
		while pending.len() >= AUDIO_FRAME {
			sequence = sequence.wrapping_add(1);
			packet[..4].copy_from_slice(&sequence.to_le_bytes());
			if let Ok(len) = encoder.encode_float(&pending[..AUDIO_FRAME], &mut packet[4..]) {
				shared.send(wire::AUDIO, &packet[..4 + len]).await;
			}
			pending.drain(..AUDIO_FRAME);
		}
	}
}

/// The captured display: the primary one, whose top-left is the virtual desktop's origin.
#[cfg(target_os = "windows")]
struct Display(usize);

#[cfg(target_os = "windows")]
impl Display {
	fn primary() -> Result<Self, &'static str> {
		windows_capture::monitor::Monitor::primary()
			.map(|monitor| Self(monitor.as_raw_hmonitor() as usize))
			.map_err(|_| "The primary display is unavailable")
	}

	/// The same id screen capture gives this display.
	fn source(&self) -> SourceId {
		SourceId::Display(self.0 as u64)
	}

	/// Pictures per second the display shows.
	fn refresh(&self) -> Option<u32> {
		windows_capture::monitor::Monitor::from_raw_hmonitor(self.0 as *mut _)
			.refresh_rate()
			.ok()
	}

	/// Current mode in physical pixels.
	fn size(&self) -> Option<(u32, u32)> {
		let monitor = windows_capture::monitor::Monitor::from_raw_hmonitor(self.0 as *mut _);
		Some((monitor.width().ok()?, monitor.height().ok()?))
			.filter(|(width, height)| *width > 0 && *height > 0)
	}
}

#[cfg(not(target_os = "windows"))]
struct Display;

#[cfg(not(target_os = "windows"))]
impl Display {
	fn primary() -> Result<Self, &'static str> {
		Err("Being controlled is available on Windows")
	}
	fn source(&self) -> SourceId {
		SourceId::SystemPicker
	}
	fn refresh(&self) -> Option<u32> {
		None
	}
	fn size(&self) -> Option<(u32, u32)> {
		None
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn pictures_go_at_the_displays_own_size() {
		for size in [
			(1920, 1080),
			(2560, 1440),
			(1366, 768),
			(1600, 900),
			(3440, 1440),
		] {
			assert_eq!(stream_size(size), size);
			// No letterbox: the picture is all screen.
			assert_eq!(content(size, size), [0, 0, size.0, size.1]);
		}
		// Bigger displays scale to fit, keeping their shape and even sides.
		let (width, height) = stream_size((3840, 2160));
		assert!(u64::from(width) * u64::from(height) <= MAX_STREAM_PIXELS);
		assert_eq!((width % 2, height % 2), (0, 0));
		assert!((f64::from(width) / f64::from(height) - 16.0 / 9.0).abs() < 0.01);
		assert!(stream_size((7680, 1440)).0 <= 3840);
		assert!(stream_size((1440, 2560)).1 <= 2160);
		assert!(
			Settings {
				source: SourceId::Display(1),
				width: 1366,
				height: 768,
				fps: 60,
				cursor: false,
				audio: true,
			}
			.valid()
		);
	}

	#[test]
	fn the_rate_backs_off_for_loss_or_a_queue_and_grows_on_a_clear_link() {
		assert_eq!(ceiling((1920, 1080), 60), 19_906_560);
		assert!(ceiling((2560, 1440), 60) > 35_000_000);
		assert_eq!(ceiling((3440, 1440), 120), crate::screen::MAX_BITRATE);
		assert_eq!(ceiling((1280, 720), 60), 8_847_360);
		assert_eq!(next_rate(10_000_000, 0, 0), 11_000_000);
		assert_eq!(next_rate(10_000_000, 15, 0), 10_000_000);
		assert_eq!(next_rate(10_000_000, 0, QUEUE_HOLD_MS), 10_000_000);
		assert_eq!(next_rate(10_000_000, 40, 0), 7_500_000);
		assert_eq!(next_rate(10_000_000, 0, QUEUE_CUT_MS), 7_500_000);
	}

	#[test]
	fn content_rect_matches_the_encoder_letterbox() {
		assert_eq!(content((1920, 1080), (1920, 1080)), [0, 0, 1920, 1080]);
		assert_eq!(content((3840, 2160), (1920, 1080)), [0, 0, 1920, 1080]);
		// Ultrawide: bars above and below; 4:3 and portrait: pillars.
		assert_eq!(content((2560, 1080), (1920, 1080)), [0, 135, 1920, 810]);
		assert_eq!(content((1600, 1200), (1920, 1080)), [240, 0, 1440, 1080]);
		assert_eq!(content((1080, 1920), (1920, 1080)), [656, 0, 608, 1080]);
		assert_eq!(content((1366, 768), (1280, 720)), [0, 0, 1280, 720]);
		assert_eq!(content((1280, 1024), (1280, 720)), [190, 0, 900, 720]);
	}
}
