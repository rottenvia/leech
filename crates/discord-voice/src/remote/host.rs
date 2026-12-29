//! The controlled PC: captures its primary display, sends video and system audio, and injects
//! the viewer's input while the permission allows it.
use super::{End, Input, Link, MouseButton, Permission, Shared, stopped, wire};
use crate::screen::{AudioChunk, EncodedFrame, Settings, SourceId, Worker};
use crate::video::Rate;
use opus2::{Application, Bitrate, Channels, Encoder};
use platform::peer_cursor::{self, PeerCursor, Shape};
use platform::power_guard::PowerGuard;
use platform::remote_input::{Helper, Injector, ScreenRect, Seen};
use std::collections::VecDeque;
use std::sync::{
	Arc, Mutex, PoisonError,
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
	/// How often the viewer clicked or typed into Leech here, which ignores it, while the host's
	/// own hand rested.
	pub in_the_way: u32,
}

const START_BITRATE: u32 = 8_000_000;
const MIN_BITRATE: u32 = 1_000_000;
/// Largest picture sent: the host's own pixels up to this count (3440x1440), so text and
/// edges reach the viewer as they look on the host; a bigger display scales to fit it.
const MAX_STREAM_PIXELS: u64 = 3440 * 1440;
/// Round trip above the link's quietest one: packets are queuing in a router, so the rate
/// stops growing, and comes down before the queue turns into delay.
const QUEUE_HOLD: Duration = Duration::from_millis(15);
const QUEUE_CUT: Duration = Duration::from_millis(40);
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
/// Milliseconds a picture's datagrams spread over, and the least and the most that go in one: a
/// whole picture at line speed overruns a router or Wi-Fi well below the rate they carry. At the
/// least (77 Mbps) a slower link delivers the last one no later than it would have anyway.
const SPREAD: usize = 5;
const MIN_BURST: usize = 8;
const BURST: usize = 32;
/// Pictures kept for the viewer to ask lost pieces of again: a quarter second at 120 a second.
const RECENT_FRAMES: usize = 32;
const RECENT_BYTES: usize = 2 * crate::screen::MAX_ENCODED_BYTES;
/// Of the bitrate, what may go again; saved up for this many seconds, and at least so many bytes.
const AGAIN_SHARE: f64 = 0.25;
const AGAIN_SAVED: f64 = 0.4;
const AGAIN_LEAST: f64 = 32_000.0;
/// Cursor-capture checks; state also goes out every fifth tick.
const TICK: Duration = Duration::from_millis(100);
const STATE_TICKS: u32 = 5;
/// The host's own pointer goes out this often while it moves, and otherwise as often as
/// [`PLACE_AGAIN`] in case one got lost.
const PLACE_EVERY: Duration = Duration::from_millis(8);
const PLACE_AGAIN: Duration = Duration::from_millis(250);
/// Its picture again this often.
const POINTER_EVERY: Duration = Duration::from_secs(2);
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
	/// Looks at the cursor, in case no input came.
	Look,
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
	in_the_way: Arc<AtomicU32>,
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

/// Where this PC's own pointer is.
#[cfg(not(all(test, target_os = "windows")))]
use peer_cursor::own_place;

/// Tests move this one, never the real pointer.
#[cfg(all(test, target_os = "windows"))]
pub(super) static TEST_PLACE: std::sync::Mutex<Option<(i32, i32)>> = std::sync::Mutex::new(None);
#[cfg(all(test, target_os = "windows"))]
fn own_place() -> Option<(i32, i32)> {
	TEST_PLACE.lock().unwrap().or_else(peer_cursor::own_place)
}

/// Refusals the injector noted, reported in the next state.
const REFUSED_OWN: u8 = 1;
const REFUSED_ELEVATED: u8 = 2;
const REFUSED_POWER: u8 = 4;

impl Host {
	/// Starts capture and the session on `link`.
	/// `wake` runs when the session ends. Tasks run on the link's own media thread, so `runtime`
	/// is unused.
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
		let in_the_way = Arc::new(AtomicU32::new(0));
		match launch(
			&mut link,
			config,
			kbps.clone(),
			&hand,
			admin.clone(),
			(away.clone(), in_the_way.clone()),
		) {
			Ok((config, inject)) => Ok(Self {
				link,
				config,
				kbps,
				hand,
				inject,
				admin,
				away,
				in_the_way,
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
			in_the_way: self.in_the_way.load(Ordering::Relaxed),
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
	(away, in_the_way): (Arc<AtomicBool>, Arc<AtomicU32>),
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
		// The viewer draws both pointers itself: they keep up with the hand that moves them, and
		// a pointer that moves alone costs no picture.
		cursor: false,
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
	let (pointer, moved) = watch::channel(Seen::default());
	std::thread::Builder::new()
		.name("remote-input".into())
		.spawn(move || inject_loop(rect, commands, &taken, &noted, &admin, &pointer))
		.map_err(|_| "Remote control input could not start")?;

	let audio = Arc::new(AtomicBool::new(config.audio));
	let (config_send, configs) = watch::channel(config);
	let runtime = shared.runtime.clone();
	let recent = Arc::new(Mutex::new(Recent::default()));
	runtime.spawn(send_video(shared.clone(), video.frames, recent.clone()));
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
		in_the_way,
		audio,
		display,
		screen,
		stream,
		pointer,
		moved,
		keyframe_at: Instant::now(),
		kbps,
		measured: (Instant::now(), 0),
		rate: Steady::new(START_BITRATE.min(max_bitrate)),
		recent,
		taken: hand.0.subscribe(),
		refused,
		report: 0,
		pieces: wire::PointerPieces::default(),
		place: None,
		own: peer_cursor::own_pointer()
			.map(|shape| wire::pointer_pieces(&shape))
			.unwrap_or_default(),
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

/// Owns the injector on its own MMCSS thread, so a game's load cannot delay input; dropping
/// it at the end releases everything still held and closes the administrator helper. Input
/// still queued when the host takes its PC back is dropped.
fn inject_loop(
	rect: ScreenRect,
	mut commands: mpsc::Receiver<Command>,
	taken: &watch::Receiver<bool>,
	refused: &AtomicU8,
	admin: &AtomicBool,
	pointer: &watch::Sender<Seen>,
) {
	let _resolution = crate::timer::Resolution::acquire();
	let mut injector = Injector::new(rect);
	// The controller's own pointer, beside this PC's, and the hook that keeps this PC's own
	// mouse apart from it; gone with the session.
	let mut peer = PeerCursor::start();
	let _guard = PowerGuard::start(
		"The person controlling this PC with Leech tried to turn it off".to_owned(),
	);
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
			Command::Look => {}
		}
		injector.settle();
		if let Some(peer) = &mut peer {
			peer.place(injector.peer().filter(|_| !*taken.borrow()));
		}
		let now = injector.seen();
		pointer.send_if_modified(|before| std::mem::replace(before, now) != now);
		let noted = injector.take_refused();
		let bits = (u8::from(noted.own) * REFUSED_OWN)
			| (u8::from(noted.elevated) * REFUSED_ELEVATED)
			| (u8::from(noted.power) * REFUSED_POWER);
		if noted.power {
			client_core::journal::note(
				"remote",
				"the controller may not turn this PC off".to_owned(),
			);
		}
		if bits != 0 {
			refused.fetch_or(bits, Ordering::Relaxed);
		}
		// A write to the helper failed: it is gone.
		if helper && !injector.helper_running() {
			admin.store(false, Ordering::Relaxed);
		}
	}
	admin.store(false, Ordering::Relaxed);
	let (presses, took) = peer_cursor::own_presses();
	let (waited, forgotten) = injector.take_waited();
	if peer.is_some() && presses + took > 0 {
		client_core::journal::note(
			"remote",
			format!(
				"this PC's own mouse: {presses} presses, took the cursor back {took} times; \
				{waited} strokes of the controller waited for it, {forgotten} of them were forgotten"
			),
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
	in_the_way: Arc<AtomicU32>,
	audio: Arc<AtomicBool>,
	display: Display,
	screen: (u32, u32),
	stream: (u32, u32),
	pointer: Seen,
	/// The same as the input thread sees it, at once.
	moved: watch::Receiver<Seen>,
	keyframe_at: Instant,
	kbps: Arc<AtomicU32>,
	measured: (Instant, u64),
	rate: Steady,
	recent: Arc<Mutex<Recent>>,
	/// The host holds its take-over key.
	taken: watch::Receiver<bool>,
	/// Refusals noted by the injector since the last look.
	refused: Arc<AtomicU8>,
	/// Refusals going out with the next state.
	report: u8,
	/// The controller's pointer picture, coming in.
	pieces: wire::PointerPieces,
	/// Where this PC's own pointer was last said to be, and when.
	place: Option<(wire::Place, Instant)>,
	/// Its picture, for the viewer to draw it with.
	own: Vec<Vec<u8>>,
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
		let mut place = tokio::time::interval(PLACE_EVERY);
		place.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
		let mut picture = tokio::time::interval(POINTER_EVERY);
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
				_ = place.tick() => self.send_place().await,
				_ = picture.tick() => {
					for piece in &self.own {
						self.shared.send(wire::POINTER, piece).await;
					}
				}
				_ = tick.tick() => {
					ticks = ticks.wrapping_add(1);
					// The input thread looks only when something comes.
					self.command(Command::Look, false);
					let refused = self.refused.swap(0, Ordering::Relaxed);
					self.report |= refused;
					if refused & REFUSED_OWN != 0 && peer_cursor::hand_rests() {
						self.in_the_way.fetch_add(1, Ordering::Relaxed);
						self.shared.wake();
					}
					let mut changed = self.report != 0;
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
					let trips = self.shared.trips.each_ref();
					let bitrate = self.rate.report(
						permille,
						trips.map(|trip| trip.load(Ordering::Relaxed)),
						self.shared.sent.load(Ordering::Relaxed),
						self.max_bitrate,
						Instant::now(),
					);
					self.bitrate.store(bitrate, Ordering::Release);
				}
			}
			wire::RESEND => {
				let again = self
					.recent
					.lock()
					.unwrap_or_else(PoisonError::into_inner)
					.again(
						payload,
						self.bitrate.load(Ordering::Acquire),
						Instant::now(),
					);
				if let Some((id, frame, pieces)) = again {
					let shared = self.shared.clone();
					self.shared
						.runtime
						.spawn(async move { send_again(&shared, id, &frame, &pieces).await });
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

	/// Tells the viewer where this PC's own pointer is, when that changed or some time passed.
	async fn send_place(&mut self) {
		let hidden = self.pointer.hidden && !peer_cursor::apart();
		let (width, height) = (self.screen.0 as f32, self.screen.1 as f32);
		let at = own_place()
			.filter(|_| !hidden)
			.map(|(x, y)| ((x as f32 + 0.5) / width, (y as f32 + 0.5) / height))
			.filter(|(x, y)| (0.0..=1.0).contains(x) && (0.0..=1.0).contains(y));
		let look = peer_cursor::look();
		if self.place.is_some_and(|(last, sent)| {
			(last.at, last.look) == (at, look) && sent.elapsed() < PLACE_AGAIN
		}) {
			return;
		}
		let sequence = self
			.place
			.map_or(0, |(last, _)| last.sequence.wrapping_add(1));
		let place = wire::Place { sequence, at, look };
		self.place = Some((place, Instant::now()));
		self.shared.send(wire::PLACE, &place.encode()).await;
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
			refused_power: self.report & REFUSED_POWER != 0,
			audio: self.config.audio,
			relative_mouse: self.pointer.locked,
			pointer_shown: self.pointer.shown,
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

/// Finds the rate the link carries from the viewer's loss reports and the pings, and stays just
/// below it like a screen share does ([`Rate`]).
pub(super) struct Steady {
	rate: Rate,
	/// Bytes sent up to the last report.
	sent: u64,
}

impl Steady {
	pub(super) fn new(bitrate: u32) -> Self {
		let mut rate = Rate::new(bitrate, tokio::time::Instant::now());
		rate.target = bitrate;
		rate.queue = [QUEUE_HOLD, QUEUE_CUT];
		Self { rate, sent: 0 }
	}

	/// The bitrate after a loss report. `trips` are the last two round trips in milliseconds,
	/// newest first, and `sent` is every byte so far.
	pub(super) fn report(
		&mut self,
		permille: u16,
		trips: [u32; 2],
		sent: u64,
		maximum: u32,
		now: Instant,
	) -> u32 {
		let now = tokio::time::Instant::from_std(now);
		let rate = &mut self.rate;
		rate.maximum = maximum;
		rate.sent(
			(sent.saturating_sub(self.sent) / wire::MAX_DATAGRAM as u64) as u32,
			0,
		);
		self.sent = sent;
		for trip in trips.into_iter().rev().filter(|trip| *trip > 0) {
			rate.round_trip(Duration::from_millis(trip.into()), now);
		}
		let lost = u32::from(permille.min(1000)) * 255 / 1000;
		rate.observe(Some(lost as u8), None, now);
		rate.tick(now);
		rate.target = rate.target.max(MIN_BITRATE);
		rate.target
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

/// How many of a picture's `total` datagrams may be out `elapsed` after its first.
pub(super) fn due(total: usize, elapsed: Duration) -> usize {
	total.div_ceil(SPREAD).clamp(MIN_BURST, BURST) * (elapsed.as_millis() as usize + 1)
}

/// Waits until datagram `index` of `total` may go; a late wake lets the ones it held up go too.
async fn turn(began: Instant, index: usize, total: usize) {
	while index >= due(total, began.elapsed()) {
		tokio::time::sleep(Duration::from_millis(1)).await;
	}
}

/// Fragment `index` of picture `id`.
pub(super) fn piece(id: u32, frame: &EncodedFrame, index: usize) -> wire::Fragment<'_> {
	let start = index * wire::MAX_FRAGMENT;
	let end = frame.data.len().min(start + wire::MAX_FRAGMENT);
	wire::Fragment {
		frame: id,
		index: index as u16,
		count: frame.data.len().div_ceil(wire::MAX_FRAGMENT) as u16,
		keyframe: frame.keyframe,
		timestamp: frame.timestamp,
		data: &frame.data[start..end],
	}
}

/// The pictures sent last, for the viewer to ask lost pieces of again.
#[derive(Default)]
pub(super) struct Recent {
	frames: VecDeque<(u32, Arc<EncodedFrame>)>,
	bytes: usize,
	/// Bytes that may go again, as of then.
	credit: f64,
	at: Option<Instant>,
}

impl Recent {
	pub(super) fn keep(&mut self, id: u32, frame: Arc<EncodedFrame>) {
		self.bytes += frame.data.len();
		self.frames.push_back((id, frame));
		while self.frames.len() > RECENT_FRAMES || self.bytes > RECENT_BYTES {
			let Some((_, old)) = self.frames.pop_front() else {
				break;
			};
			self.bytes -= old.data.len();
		}
	}

	/// What a [`wire::RESEND`] asks for. All of it or nothing, since a picture is no use in part,
	/// and only within a share of `bitrate`, whatever the viewer asks.
	pub(super) fn again(
		&mut self,
		request: &[u8],
		bitrate: u32,
		now: Instant,
	) -> Option<(u32, Arc<EncodedFrame>, Vec<u16>)> {
		let (id, mut pieces) = wire::read_resend(request)?;
		let frame = self
			.frames
			.iter()
			.find(|(known, _)| *known == id)?
			.1
			.clone();
		let count = frame.data.len().div_ceil(wire::MAX_FRAGMENT) as u16;
		if pieces.is_empty() {
			pieces = (0..count).collect();
		}
		pieces.retain(|index| *index < count);
		let share = f64::from(bitrate) / 8.0 * AGAIN_SHARE;
		let saved = (share * AGAIN_SAVED).max(AGAIN_LEAST);
		let earned = self.at.map_or(saved, |at| {
			now.saturating_duration_since(at).as_secs_f64() * share
		});
		self.credit = (self.credit + earned).min(saved);
		self.at = Some(now);
		let cost = (pieces.len() * wire::MAX_DATAGRAM) as f64;
		if pieces.is_empty() || cost > self.credit {
			return None;
		}
		self.credit -= cost;
		Some((id, frame, pieces))
	}
}

/// Sends pieces of a picture once more, each sealed anew under its own counter.
async fn send_again(shared: &Shared, id: u32, frame: &EncodedFrame, pieces: &[u16]) {
	let mut payload = [0; wire::MAX_PAYLOAD];
	let began = Instant::now();
	for (at, &index) in pieces.iter().enumerate() {
		turn(began, at, pieces.len()).await;
		let len = piece(id, frame, index.into()).write(&mut payload);
		shared.send(wire::VIDEO, &payload[..len]).await;
	}
}

/// Fragments each access unit, spread over a few milliseconds. Pointers, states and sound go out
/// from tasks of their own in between.
async fn send_video(
	shared: Arc<Shared>,
	mut frames: mpsc::Receiver<EncodedFrame>,
	recent: Arc<Mutex<Recent>>,
) {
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
		let frame = Arc::new(frame);
		recent
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.keep(id, frame.clone());
		let groups = wire::repairs(count);
		repairs.clear();
		repairs.resize(groups * wire::MAX_FRAGMENT, 0);
		let last = frame.data.len() - (count - 1) * wire::MAX_FRAGMENT;
		let began = Instant::now();
		for index in 0..count {
			let fragment = piece(id, &frame, index);
			let start = index % groups * wire::MAX_FRAGMENT;
			wire::combine(
				&mut repairs[start..start + wire::MAX_FRAGMENT],
				fragment.data,
			);
			turn(began, index, count + groups).await;
			if *stop.borrow() {
				return;
			}
			let len = fragment.write(&mut payload);
			shared.send(wire::VIDEO, &payload[..len]).await;
		}
		// A lost fragment would hold the picture up until it was asked for and came again.
		for (index, data) in repairs.chunks(wire::MAX_FRAGMENT).enumerate() {
			turn(began, count + index, count + groups).await;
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
	fn the_most_a_picture_may_use_follows_its_size() {
		assert_eq!(ceiling((1920, 1080), 60), 19_906_560);
		assert!(ceiling((2560, 1440), 60) > 35_000_000);
		assert_eq!(ceiling((3440, 1440), 120), crate::screen::MAX_BITRATE);
		assert_eq!(ceiling((1280, 720), 60), 8_847_360);
	}

	#[test]
	fn a_picture_spreads_over_less_than_a_frame() {
		let ms = Duration::from_millis;
		// A still screen's few datagrams go at once.
		assert!(due(8, ms(0)) >= 8);
		// 27 Mbps at 120 a second, and a picture several times that.
		for (total, least, most) in [(28, 3, 4), (150, 4, 5)] {
			assert!(due(total, ms(least - 1)) < total && due(total, ms(most)) >= total);
		}
		assert_eq!(due(4000, ms(9)), 10 * BURST);
	}

	#[test]
	fn lost_pieces_go_again_within_a_share_of_the_bitrate() {
		let now = Instant::now();
		let frame = |fragments: usize| {
			Arc::new(EncodedFrame {
				data: (0..fragments * wire::MAX_FRAGMENT - 7)
					.map(|at| (at % 251) as u8)
					.collect(),
				timestamp: 5,
				keyframe: false,
			})
		};
		let mut recent = Recent::default();
		for id in 1..=40 {
			recent.keep(id, frame(4));
		}
		assert_eq!(recent.frames.len(), RECENT_FRAMES);
		assert_eq!(
			recent.bytes,
			RECENT_FRAMES * (4 * wire::MAX_FRAGMENT - 7),
			"what left is not counted"
		);
		let mut ask =
			|id, pieces: &[u16], now| recent.again(&wire::resend(id, pieces), 8_000_000, now);
		// Named pieces, and only ones there are; all of a picture that never came.
		let (id, kept, pieces) = ask(40, &[1, 3, 9], now).unwrap();
		assert_eq!((id, pieces), (40, vec![1, 3]));
		assert_eq!(piece(id, &kept, 3).data.len(), wire::MAX_FRAGMENT - 7);
		assert_eq!(ask(39, &[], now).unwrap().2, [0, 1, 2, 3]);
		// Too long ago, never sent, or nothing real.
		assert!(ask(2, &[], now).is_none() && ask(41, &[], now).is_none());
		assert!(ask(40, &[9], now).is_none());
		// Whatever is asked for over ten seconds, no more than a quarter of the bitrate goes.
		let mut again = 0;
		for step in 0..10_000 {
			if let Some((_, _, pieces)) = ask(40, &[], now + Duration::from_millis(step)) {
				again += pieces.len() * wire::MAX_DATAGRAM;
			}
		}
		assert!((2_300_000..2_650_000).contains(&again), "{again} bytes");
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
