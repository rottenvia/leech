//! Remote control on the desktop: signals through hidden direct messages, the connection
//! and media through `discord_voice::remote`, and the keyboard through one low-level hook.
//! The interface in `ui::remote` draws each [`Phase`]; this module moves it along.
use crate::{egui, gpu_video::VideoTexture};
use client_core::{
	Command, State,
	remote::{Kind, Received, Signal},
};
use discord_voice::remote::{
	self as net, End, Endpoint, Host, HostConfig, HostStatus, Link, Offer, Viewer,
};
use model::Id;
use model::notification_preferences::Sound;
use platform::keyboard_hook::{Hook, KeyEvent};
use platform::raw_mouse::{self, MouseEvent, RawMouse};
use platform::remote_input::helper::{self, Helper, HostKey};
use std::{
	sync::{Arc, Mutex, mpsc},
	time::{Duration, Instant},
};
use ui::remote::{Grant, MouseButton, MouseInput, Permission, Phase, Request, Viewing};

/// How long hole punching may take.
const CONNECT: Duration = Duration::from_secs(10);
/// How often the controller tells the other PC what it holds.
const HELD_EVERY: Duration = Duration::from_millis(100);
/// The controller hears again that a click went nowhere after this long.
const NOTICE_EVERY: Duration = Duration::from_secs(30);
/// Escape held this long gives Leech back; a shorter press goes to the other PC.
const LEAVE_AFTER: Duration = Duration::from_secs(1);
/// The mouse is asked for its DPI this often while remote control is in use: a button on it may
/// change that, and a wireless one may have been asleep.
const DPI_EVERY: Duration = Duration::from_secs(5);
/// The same while it does not say: it may be asleep, or just plugged in.
const DPI_RETRY: Duration = Duration::from_secs(2);

/// The keyboard hook is renewed at most this often when keys get past it.
const HOOK_EVERY: Duration = Duration::from_secs(1);

const VK_TAB: u16 = 0x09;
const VK_ESCAPE: u16 = 0x1B;
const VK_LWIN: u16 = 0x5B;
const VK_RWIN: u16 = 0x5C;
const VK_PAUSE: u16 = 0x13;
const VK_NUMLOCK: u16 = 0x90;
const VK_RSHIFT: u16 = 0xA1;
const VK_LMENU: u16 = 0xA4;
const VK_RMENU: u16 = 0xA5;
/// F24, which nothing uses: pressed between Alt's down and up on the other PC, it keeps that
/// from opening a menu there.
const F24: u16 = 0x76;
/// Alt's scan code, on either side.
const ALT: u16 = 0x38;

type Gathered = mpsc::Receiver<Result<Endpoint, &'static str>>;
type Connected = mpsc::Receiver<Result<Link, &'static str>>;

/// What a session waits on.
enum Stage {
	/// The request or offer came in; nothing is gathered until it is accepted.
	Asked,
	Gathering(Gathered),
	/// This side's offer is out; the other side's is still to come.
	Ready(Endpoint),
	Connecting(Connected),
	/// Connected while the host's setup is still open.
	Linked(Link),
	Hosting(Host),
	/// Locked: the hook thread sends keys through it too.
	Viewing(Arc<Mutex<Viewer>>),
}

struct Session {
	id: u64,
	peer: Id,
	name: String,
	/// This PC is the one controlled.
	host: bool,
	stage: Stage,
	/// The signal this side sends once its offer is gathered.
	announce: Kind,
	theirs: Option<Offer>,
	/// The host's setup finished with this grant.
	grant: Option<Grant>,
	/// What the running host last got.
	config: Option<HostConfig>,
	texture: VideoTexture,
	held_at: Instant,
	/// Refusal counts already shown (Leech itself, administrator apps, turning it off) and when.
	refusals: [(u32, Option<Instant>); 3],
	/// This PC is controlled: the helper for programs running as administrator.
	elevation: Elevation,
	/// How often Leech here was in the controller's way, as far as it was moved aside.
	in_the_way: u32,
	pace: Pace,
}

/// How smoothly the other side's pointer moved here, for the journal.
#[derive(Default)]
struct Pace {
	place: Option<(f32, f32)>,
	last: Option<Instant>,
	/// While it moved: how long, how often that came in and was drawn, and longer stops.
	moving: Duration,
	came: u32,
	drawn: u32,
	stops: u32,
	moves: u32,
}

impl Pace {
	/// This frame shows it at `place`, after `moves` changes in all.
	fn draw(&mut self, place: Option<(f32, f32)>, moves: u32, now: Instant) {
		if place == self.place {
			return;
		}
		self.place = place;
		let gap = self.last.replace(now).map(|last| now - last);
		// After a longer rest it is a new motion.
		if let Some(gap) = gap.filter(|gap| *gap < Duration::from_millis(200)) {
			self.moving += gap;
			self.came += moves.wrapping_sub(self.moves);
			self.drawn += 1;
			self.stops += u32::from(gap > Duration::from_millis(40));
		}
		self.moves = moves;
	}

	fn summary(&self) -> Option<String> {
		let seconds = self.moving.as_secs_f32();
		(seconds >= 1.0).then(|| {
			format!(
				"their pointer moved for {seconds:.0} s: {:.0} places a second came in, {:.0} were drawn, {} stops over 40 ms",
				self.came as f32 / seconds,
				self.drawn as f32 / seconds,
				self.stops
			)
		})
	}
}

impl Drop for Pace {
	fn drop(&mut self) {
		if let Some(summary) = self.summary() {
			client_core::journal::note("remote", summary);
		}
	}
}

/// The administrator helper on the controlled PC (`platform::remote_input::helper`). It belongs
/// to every session: accepting the request says that the controller gets every app.
#[derive(Default)]
struct Elevation {
	/// Windows' prompt was declined or the helper is gone: not again in this session.
	off: bool,
	/// Windows may be asking; the helper arrives here.
	asking: Option<mpsc::Receiver<Result<Helper, helper::Failure>>>,
	/// Started during the setup, for when control starts.
	ready: Option<Helper>,
	/// Handed to the session, and there at the last look.
	running: bool,
	/// The host's keys the running helper watches: pause, take over.
	watched: [Option<(u16, bool)>; 2],
}

impl Elevation {
	/// Starts the helper and hands it over once control started. `host` is the session from then
	/// on. Returns why there is none, once.
	fn sync(
		&mut self,
		host: Option<(&Host, HostStatus)>,
		shared: &Arc<Mutex<Shared>>,
		ctx: &egui::Context,
	) -> Option<&'static str> {
		if self.off {
			return None;
		}
		let arrived = match self.asking.as_ref().map(mpsc::Receiver::try_recv) {
			Some(Ok(result)) => Some(result),
			Some(Err(mpsc::TryRecvError::Disconnected)) => Some(Err(helper::Failure::Failed)),
			Some(Err(mpsc::TryRecvError::Empty)) | None => None,
		};
		let failed = if self.running && host.is_some_and(|(_, status)| !status.admin) {
			Some(("stopped", "Leech's helper stopped"))
		} else {
			match arrived {
				Some(Ok(helper)) => {
					self.asking = None;
					self.ready = Some(helper);
					client_core::journal::note("remote", "admin helper started".to_owned());
					None
				}
				Some(Err(helper::Failure::Declined)) => {
					Some(("declined", "Windows' prompt was declined"))
				}
				Some(Err(helper::Failure::Failed)) => {
					Some(("failed", "Leech's helper did not start"))
				}
				None => None,
			}
		};
		if let Some((outcome, why)) = failed {
			client_core::journal::note("remote", format!("admin helper {outcome}"));
			*self = Self {
				off: true,
				..Self::default()
			};
			return Some(why);
		}
		if let Some((host, _)) = host
			&& let Some(helper) = self.ready.take()
		{
			self.running = host.use_helper(Some(helper));
			// The session is ending: no second prompt for it.
			self.off = !self.running;
		}
		if self.asking.is_none() && self.ready.is_none() && !self.running {
			self.asking = Some(start_helper(shared, ctx));
		}
		None
	}

	/// Tells the running helper which of the host's keys to catch.
	fn watch(&mut self, host: &Host, keys: [Option<(u16, bool)>; 2]) {
		if self.running && self.watched != keys && host.watch_keys(keys) {
			self.watched = keys;
		}
	}
}

/// Starts the helper through the UAC prompt, off the UI thread. Dropping the receiver ends it.
fn start_helper(
	shared: &Arc<Mutex<Shared>>,
	ctx: &egui::Context,
) -> mpsc::Receiver<Result<Helper, helper::Failure>> {
	let (send, receive) = mpsc::sync_channel(1);
	let (shared, wake) = (shared.clone(), ctx.clone());
	// A thread that did not start leaves a receiver that reports the failure.
	let _ = std::thread::Builder::new()
		.name("admin-helper".into())
		.spawn(move || {
			let keys = wake.clone();
			let _ = send.send(Helper::start(move |key| host_key(&shared, &keys, key)));
			wake.request_repaint();
		});
	receive
}

#[derive(Default)]
enum Mode {
	#[default]
	Pass,
	/// The next key binds.
	Bind,
	/// This PC is controlled: the pause key pauses, and holding the take-over key gives this
	/// PC's own mouse and keyboard back.
	Host {
		pause: Option<(u16, bool)>,
		take_over: Option<(u16, bool)>,
		hand: Option<net::Hand>,
	},
	/// This PC controls: keys go to the other one, through [`Shared::viewer`].
	View {
		overlay: Option<(u16, bool)>,
		keyboard: bool,
	},
	/// This PC watches the other one without steering it: only the label key is Leech's.
	Watch { overlay: Option<(u16, bool)> },
}

enum Caught {
	Bound(u16, bool),
	CancelBind,
	Pause,
	Minimize,
	Overlay,
}

/// This PC's mouse on its way to the other one, as it moves: the mouse's own thread fills and
/// sends it, the interface says where the other screen is and how much a count is worth there.
/// Locked after [`Shared`] and before the viewer.
struct Steer {
	/// Where the other screen shows in the window, in its physical pixels.
	area: egui::Rect,
	/// A game there captured the mouse: the pointer's place means nothing.
	relative: bool,
	/// For a while already, so not only because Windows hides a pointer while typing, and not
	/// only because of a button that is up again.
	settled: bool,
	/// Where the pointer was when the last button went down, or is now.
	anchor: Option<(i32, i32)>,
	scale: f32,
	/// Parts of a count the scale left over.
	carry: egui::Vec2,
	/// Buttons held on the other PC.
	held: Vec<net::MouseButton>,
	/// The pointer, as fractions of the other screen.
	at: (f32, f32),
	outside: bool,
}

impl Steer {
	fn new(area: egui::Rect, scale: f32) -> Self {
		Self {
			area,
			relative: false,
			settled: false,
			anchor: None,
			scale,
			carry: egui::Vec2::ZERO,
			held: Vec::new(),
			at: (0.5, 0.5),
			outside: false,
		}
	}

	/// The pointer stays where it is in the window, as the one there does: a game turns the view
	/// with it, at once while a button is held.
	fn pinned(&self) -> Option<(i32, i32)> {
		(self.relative && (self.settled || !self.held.is_empty()))
			.then_some(self.anchor)
			.flatten()
	}

	/// What `events` come to on the other PC, with the pointer now at `pointer` in the window.
	/// Nothing while it is off the other screen, except in a game and while dragging.
	fn inputs(&mut self, events: &[MouseEvent], pointer: Option<(i32, i32)>) -> Vec<net::Input> {
		let mut inputs = Vec::with_capacity(events.len() + 1);
		let pinned = self.pinned();
		let pressed = events
			.iter()
			.any(|event| matches!(event, MouseEvent::Button { down: true, .. }));
		if pinned.is_none() && (self.held.is_empty() || pressed) {
			self.anchor = pointer;
		}
		let pointer = pinned.or(pointer);
		let pointer = pointer.map(|(x, y)| egui::pos2(x as f32, y as f32));
		let was_outside = self.outside;
		self.outside = !pointer.is_some_and(|pointer| self.area.contains(pointer));
		if let Some(pointer) = pointer
			&& self.area.is_positive()
		{
			let at = (pointer - self.area.min) / self.area.size();
			self.at = (at.x.clamp(0.0, 1.0), at.y.clamp(0.0, 1.0));
		}
		let (x, y) = self.at;
		let here = |dx, dy| net::Input::Move { x, y, dx, dy };
		// The edge it left over still gets it; then it stays there.
		let follows = |steer: &Self| {
			steer.relative || !steer.outside || !steer.held.is_empty() || !was_outside
		};
		// Standing still: where it ended up, in case the last motion got lost.
		if events.is_empty() && follows(self) {
			inputs.push(here(0, 0));
		}
		for event in events {
			match *event {
				MouseEvent::Motion { dx, dy } => {
					if follows(self) {
						let moved = egui::vec2(dx as f32, dy as f32) * self.scale + self.carry;
						let whole = moved.round();
						self.carry = moved - whole;
						inputs.push(here(whole.x as i32, whole.y as i32));
					}
				}
				MouseEvent::Button { button, down: true } => {
					if (self.relative || !self.outside) && !self.held.contains(&button) {
						self.held.push(button);
						inputs.extend([here(0, 0), net::Input::Button { button, down: true }]);
					}
				}
				MouseEvent::Button {
					button,
					down: false,
				} => {
					if let Some(index) = self.held.iter().position(|held| *held == button) {
						self.held.swap_remove(index);
						inputs.extend([
							here(0, 0),
							net::Input::Button {
								button,
								down: false,
							},
						]);
					}
				}
				MouseEvent::Wheel { dx, dy } => {
					if self.relative || !self.outside {
						inputs.push(net::Input::Wheel { dx, dy });
					}
				}
			}
		}
		inputs
	}
}

/// Shared between the hook thread and the interface.
#[derive(Default)]
struct Shared {
	mode: Mode,
	/// The other PC, while the mode is [`Mode::View`].
	viewer: Option<Arc<Mutex<Viewer>>>,
	/// Keys swallowed on the way down, whose ups are swallowed too.
	swallowed: Vec<(u16, bool)>,
	/// Keys pressed on the other PC.
	forwarded: Vec<(u16, bool)>,
	caught: Vec<Caught>,
	/// The take-over key is down: its release hands control back.
	taking: Option<((u16, bool), net::Hand)>,
	/// When Escape went down on the other PC; held long enough, it leaves control.
	escape_at: Option<Instant>,
	/// Alt or the Windows key (its virtual key) is switching windows on this PC: until it goes
	/// up, every key is this PC's.
	switching: Option<u16>,
}

/// The mouse's own thread and what it shares with the interface.
struct Mouse {
	thread: RawMouse,
	steer: Arc<Mutex<Steer>>,
	viewer: Arc<Mutex<Viewer>>,
}

#[derive(Default)]
pub struct Remote {
	session: Option<Session>,
	hook: Option<Hook>,
	/// When it was last installed while this PC controls the other one's keyboard.
	hooked: Option<Instant>,
	shared: Arc<Mutex<Shared>>,
	/// The hook could not start; it is not retried every frame.
	hook_failed: bool,
	/// This PC's mouse while it steers the other one.
	mouse: Option<Mouse>,
	/// It could not start: the window's own pointer events steer until control is taken again.
	mouse_failed: bool,
	/// Asking the mouse for its DPI, since when.
	asking_dpi: Option<(Instant, mpsc::Receiver<platform::mouse_dpi::Reading>)>,
	/// The mouse the DPI belongs to.
	dpi_of: Option<platform::mouse_dpi::MouseId>,
	#[cfg(feature = "demo")]
	demo: Option<egui::TextureHandle>,
}

/// What the desktop does for the remote control besides sending commands.
#[derive(Default)]
pub struct Outcome {
	pub commands: Vec<Command>,
	/// Bring the main window forward.
	pub focus: bool,
	/// Move the main window out of the controller's way.
	pub aside: bool,
}

impl Remote {
	pub fn poll(
		&mut self,
		ui: &mut ui::MessagingUi,
		state: &mut State,
		ctx: &egui::Context,
		runtime: &tokio::runtime::Handle,
	) -> Outcome {
		let mut out = Outcome::default();
		if let Some(text) = ui.remote.expire() {
			ui.toasts.push(ui::design::Level::Info, text);
		}
		let (received, commands) = state.take_remote();
		out.commands = commands;
		for received in received {
			self.received(ui, state, received, ctx, &mut out);
		}
		for request in std::mem::take(&mut ui.remote.requests) {
			self.request(ui, state, request, ctx, runtime, &mut out);
		}
		self.advance(ui, state, ctx, runtime, &mut out);
		// Someone leaving the call ends what they were part of.
		if let Some(session) = &self.session
			&& !state.in_call(session.peer)
		{
			let who = if state.voice.active.is_some() {
				format!("{} is", session.name)
			} else {
				"you are".to_owned()
			};
			self.finish(ui, state, &mut out, false);
			ui.toasts.push(
				ui::design::Level::Info,
				format!("Remote control ended: {who} no longer in the call"),
			);
		}
		self.notify_refusals(ui);
		self.sync_hook(ui, ctx, state.demo);
		self.sync_mouse(ui, state.demo);
		self.read_dpi(ui, state, ctx);
		#[cfg(feature = "demo")]
		self.demo(ui, state, ctx);
		out
	}

	fn received(
		&mut self,
		ui: &mut ui::MessagingUi,
		state: &mut State,
		Received { from, signal }: Received,
		ctx: &egui::Context,
		out: &mut Outcome,
	) {
		let name = peer_name(state, from);
		match signal.kind {
			Kind::Ask | Kind::Give => {
				let offer = Offer::from_token(&signal.token);
				let running = self.session.as_ref().filter(|session| session.peer == from);
				// The same request again. Or both asked each other at once: the lower number
				// goes on, on both sides.
				if running.is_some_and(|session| {
					session.id == signal.session
						|| !session.host && session.theirs.is_none() && session.id < signal.session
				}) {
					return;
				}
				// Someone who asks again has nothing running with this PC any more, whatever it
				// looks like here: their new request takes the old one's place.
				if offer.is_some() && running.is_some() {
					self.finish(ui, state, out, false);
				}
				if self.session.is_some() || ui.remote.active() || offer.is_none() {
					// Busy: one session at a time.
					out.commands.extend(state.send_remote_signal(
						from,
						Signal {
							kind: Kind::No,
							session: signal.session,
							token: String::new(),
						},
					));
					return;
				}
				let give = signal.kind == Kind::Give;
				self.session = Some(Session {
					id: signal.session,
					peer: from,
					name: name.clone(),
					host: !give,
					stage: Stage::Asked,
					announce: Kind::Yes,
					theirs: offer,
					grant: None,
					config: None,
					texture: VideoTexture::default(),
					held_at: Instant::now(),
					refusals: [(0, None); 3],
					elevation: Elevation::default(),
					in_the_way: 0,
					pace: Pace::default(),
				});
				ui.remote.phase = Phase::Incoming {
					peer: from,
					name,
					give,
					since: ui::remote::clock(),
					opened: false,
				};
				// They may be in a game that covers the notification. Not a call's ring: this is
				// none.
				if ui.notification_options.allows(Sound::Message) {
					ui.notification_preview = Some(Sound::Message);
				}
				ctx.request_repaint();
			}
			Kind::Yes => {
				let Some(session) = self
					.session
					.as_mut()
					.filter(|session| session.id == signal.session && session.peer == from)
				else {
					return;
				};
				if session.theirs.is_none() {
					session.theirs = Offer::from_token(&signal.token);
				}
				if let Phase::Waiting { connecting, .. } = &mut ui.remote.phase {
					*connecting = true;
				}
			}
			Kind::No => {
				if self
					.session
					.as_ref()
					.is_some_and(|session| session.id == signal.session && session.peer == from)
				{
					let waiting = matches!(ui.remote.phase, Phase::Waiting { .. });
					self.finish(ui, state, out, false);
					ui.toasts.push(
						ui::design::Level::Info,
						if waiting {
							format!("{name} declined remote control")
						} else {
							format!("{name} cancelled remote control")
						},
					);
				}
			}
			// About sharing a screen: `stream_ask` takes those.
			Kind::ShowWhat | Kind::Shows | Kind::Show | Kind::ShowYes | Kind::ShowNo => {}
		}
	}

	fn request(
		&mut self,
		ui: &mut ui::MessagingUi,
		state: &mut State,
		request: Request,
		ctx: &egui::Context,
		runtime: &tokio::runtime::Handle,
		out: &mut Outcome,
	) {
		match request {
			Request::Ask(peer) => {
				// Whatever is left of an older one must not swallow this one.
				if self.session.is_some() {
					let phase = std::mem::take(&mut ui.remote.phase);
					self.finish(ui, state, out, true);
					ui.remote.phase = phase;
					ui.remote.dialog = true;
				}
				let mut id = [0; 8];
				if getrandom::fill(&mut id).is_err() {
					return;
				}
				let id = u64::from_le_bytes(id);
				self.session = Some(Session {
					id,
					peer,
					name: peer_name(state, peer),
					host: false,
					stage: Stage::Gathering(gather(id, ctx, runtime)),
					announce: Kind::Ask,
					theirs: None,
					grant: None,
					config: None,
					texture: VideoTexture::default(),
					held_at: Instant::now(),
					refusals: [(0, None); 3],
					elevation: Elevation::default(),
					in_the_way: 0,
					pace: Pace::default(),
				});
			}
			Request::Answer(true) => {
				if let Some(session) = &mut self.session
					&& matches!(session.stage, Stage::Asked)
				{
					session.stage = Stage::Gathering(gather(session.id, ctx, runtime));
				}
			}
			Request::Start(grant) => {
				if let Some(session) = &mut self.session {
					session.grant = Some(grant);
				}
			}
			Request::Change(grant) => {
				if let Some(session) = &mut self.session
					&& session.grant.is_some()
				{
					session.grant = Some(grant);
				}
			}
			Request::Answer(false) | Request::Cancel | Request::End => {
				self.finish(ui, state, out, true);
			}
			Request::Focus => out.focus = true,
		}
	}

	/// Moves the session to its next stage and mirrors it in the interface.
	fn advance(
		&mut self,
		ui: &mut ui::MessagingUi,
		state: &mut State,
		ctx: &egui::Context,
		runtime: &tokio::runtime::Handle,
		out: &mut Outcome,
	) {
		let Some(session) = &mut self.session else {
			return;
		};
		let mut failed = None;
		session.stage = match std::mem::replace(&mut session.stage, Stage::Asked) {
			Stage::Gathering(receive) => match receive.try_recv() {
				Ok(Ok(endpoint)) => {
					out.commands.extend(state.send_remote_signal(
						session.peer,
						Signal {
							kind: session.announce,
							session: session.id,
							token: endpoint.offer().to_token(),
						},
					));
					Stage::Ready(endpoint)
				}
				Ok(Err(error)) => {
					failed = Some(error);
					Stage::Asked
				}
				Err(mpsc::TryRecvError::Empty) => Stage::Gathering(receive),
				Err(mpsc::TryRecvError::Disconnected) => {
					failed = Some("Remote control could not start");
					Stage::Asked
				}
			},
			Stage::Ready(endpoint) => match session.theirs.clone() {
				Some(theirs) => {
					let (send, receive) = mpsc::sync_channel(1);
					let wake = ctx.clone();
					let host = session.host;
					runtime.spawn(async move {
						let _ = send.send(endpoint.connect(&theirs, host, CONNECT).await);
						wake.request_repaint();
					});
					Stage::Connecting(receive)
				}
				None => Stage::Ready(endpoint),
			},
			Stage::Connecting(receive) => match receive.try_recv() {
				Ok(Ok(link)) if session.host => Stage::Linked(link),
				Ok(Ok(link)) => {
					let wake = ctx.clone();
					match Viewer::start(link, runtime, move || wake.request_repaint()) {
						Ok(viewer) => {
							if !matches!(ui.remote.phase, Phase::Viewing(_)) {
								ui.remote.phase = Phase::Viewing(Box::new(Viewing::new(
									session.peer,
									session.name.clone(),
								)));
							}
							Stage::Viewing(Arc::new(Mutex::new(viewer)))
						}
						Err(error) => {
							failed = Some(error);
							Stage::Asked
						}
					}
				}
				Ok(Err(error)) => {
					failed = Some(error);
					Stage::Asked
				}
				Err(mpsc::TryRecvError::Empty) => Stage::Connecting(receive),
				Err(mpsc::TryRecvError::Disconnected) => {
					failed = Some("Remote control could not connect");
					Stage::Asked
				}
			},
			Stage::Linked(link) if link.ended().is_some() => {
				failed = link.ended().map(|end| end_text(end, true));
				Stage::Linked(link)
			}
			Stage::Linked(link) => match session.grant {
				Some(grant) => {
					let wake = ctx.clone();
					let config = config(grant, ui.remote.mouse.counts());
					let wake = move || wake.request_repaint();
					match Host::start(link, config, runtime, wake) {
						Ok(host) => {
							// It is in front after accepting, and it takes no clicks from outside.
							out.aside = true;
							session.config = Some(config);
							ui.remote.phase = Phase::Hosting {
								peer: session.peer,
								name: session.name.clone(),
								grant,
								connected: true,
								away: false,
							};
							Stage::Hosting(host)
						}
						Err(error) => {
							failed = Some(error);
							Stage::Asked
						}
					}
				}
				None => Stage::Linked(link),
			},
			Stage::Hosting(host) => {
				let status = host.status();
				if let Some(end) = status.ended {
					failed = Some(end_text(end, true));
				} else if let Phase::Hosting {
					connected, away, ..
				} = &mut ui.remote.phase
				{
					*connected = status.connected;
					*away = status.away;
				}
				if status.in_the_way != session.in_the_way {
					session.in_the_way = status.in_the_way;
					out.aside = true;
				}
				let config = session
					.grant
					.map(|grant| config(grant, ui.remote.mouse.counts()));
				if let Some(config) = config.filter(|config| session.config != Some(*config)) {
					session.config = Some(config);
					host.set(config);
				}
				Stage::Hosting(host)
			}
			Stage::Viewing(viewer) => {
				// The hook thread takes the same lock for keys: hold it only for a moment, and
				// always after the shared state, as the hook does.
				let (status, picture) = {
					let viewer = lock(&viewer);
					(viewer.status(), viewer.take_picture())
				};
				if let Some(end) = status.ended {
					failed = Some(end_text(end, false));
				} else if let Phase::Viewing(viewing) = &mut ui.remote.phase {
					// Control starts as soon as the other side finished its setup: Leech comes
					// forward and their screen grows to fullscreen.
					if status.started && !viewing.started {
						viewing.open(None);
						ui.remote.menu = ui::remote::Menu::None;
						out.focus = true;
					}
					if let Some(shape) = lock(&viewer).take_pointer() {
						viewing.their_shape = Some(pointer_texture(ctx, &shape));
					}
					viewing.their_pointer = status.their_pointer;
					session
						.pace
						.draw(status.their_pointer, status.their_moves, Instant::now());
					viewing.look = cursor_icon(status.look);
					if let Some(picture) = picture {
						viewing.texture = session.texture.upload(
							ctx,
							"remote-control",
							picture.with_data(picture.data.as_slice()),
						);
					}
					viewing.connected = status.connected;
					viewing.started = status.started;
					viewing.permission = status.permission.map(|permission| match permission {
						net::Permission::Keyboard => Permission::Keyboard,
						net::Permission::Mouse => Permission::Mouse,
						net::Permission::Full => Permission::Full,
					});
					viewing.paused = status.paused;
					viewing.taken = status.taken;
					viewing.audio = status.audio;
					viewing.screen = [status.screen.0, status.screen.1];
					viewing.relative = status.relative_mouse;
					viewing.pointer_shown = status.pointer_shown;
					viewing.rtt_ms = status.rtt_ms;
					viewing.content = status.content;
					viewing.dpi = status.dpi;
					viewing.scale = ui.remote.mouse.scale(status.dpi);
					// In another window this PC's keyboard and mouse are its own, and the other
					// side waits. The window may be minimized and not drawing, so this looks.
					let front = raw_mouse::in_front();
					if !front && viewing.capturing {
						viewing.release();
					}
					let away = status.started && !viewing.opening() && !(viewing.full && front);
					let inputs = std::mem::take(&mut viewing.inputs)
						.into_iter()
						.map(input)
						.collect::<Vec<_>>();
					if !inputs.is_empty() {
						lock(&viewer).send(&inputs);
					}
					lock(&viewer).set_away(away);
					if session.held_at.elapsed() >= HELD_EVERY {
						session.held_at = Instant::now();
						let buttons = viewing.held.iter().copied().map(button).collect::<Vec<_>>();
						// Under the locks of the hook and the mouse: what they send between
						// reading these lists and sending them would be taken for let go.
						let shared = lock(&self.shared);
						let steer = self.mouse.as_ref().map(|mouse| lock(&mouse.steer));
						let buttons = steer.as_ref().map_or(&buttons, |steer| &steer.held);
						lock(&viewer).held(&shared.forwarded, buttons);
					}
					ctx.request_repaint_after(HELD_EVERY);
				}
				Stage::Viewing(viewer)
			}
			stage => stage,
		};
		if session.host && failed.is_none() && !matches!(session.stage, Stage::Asked) {
			let host = match &session.stage {
				Stage::Hosting(host) => Some((host, host.status())),
				_ => None,
			};
			if let Some(why) = session.elevation.sync(host, &self.shared, ctx) {
				ui.toasts.push(
					ui::design::Level::Warning,
					format!(
						"{why}: {} can't use apps that run as administrator this time",
						session.name
					),
				);
			}
		}
		if let Some(error) = failed {
			let name = session.name.clone();
			self.finish(ui, state, out, false);
			ui.toasts
				.push(ui::design::Level::Info, error.replace("{name}", &name));
		}
	}

	/// Ends the session: `tell` says the other side has to hear it (it did not end it).
	fn finish(
		&mut self,
		ui: &mut ui::MessagingUi,
		state: &mut State,
		out: &mut Outcome,
		tell: bool,
	) {
		if let Some(session) = self.session.take() {
			match session.stage {
				Stage::Hosting(host) => host.end(),
				Stage::Viewing(viewer) => lock(&viewer).end(),
				Stage::Linked(link) => link.decline(),
				_ if tell => out.commands.extend(state.send_remote_signal(
					session.peer,
					Signal {
						kind: Kind::No,
						session: session.id,
						token: String::new(),
					},
				)),
				_ => {}
			}
		}
		ui.remote.phase = Phase::Idle;
		ui.remote.binding = None;
		ui.remote.dialog = false;
		ui.remote.menu = ui::remote::Menu::None;
		self.mouse = None;
		let mut shared = lock(&self.shared);
		shared.forwarded.clear();
		shared.taking = None;
		shared.mode = Mode::Pass;
		shared.viewer = None;
	}

	/// Keeps what the mouse itself says about its DPI current, off the interface's thread.
	fn read_dpi(&mut self, ui: &mut ui::MessagingUi, state: &State, ctx: &egui::Context) {
		if let Some((since, answer)) = &self.asking_dpi {
			// A mouse that is only asleep keeps what it said.
			if let Ok(read) = answer.try_recv()
				&& (read.dpi.is_some() || read.mouse != self.dpi_of)
			{
				(ui.remote.mouse.found, self.dpi_of) = (read.dpi, read.mouse);
			}
			let found = ui.remote.mouse.found.is_some();
			if since.elapsed() < if found { DPI_EVERY } else { DPI_RETRY } {
				return;
			}
		}
		// Once as soon as there is someone to control, so the button knows before it shows.
		let wanted = ui.remote.active()
			|| ui.remote.menu != ui::remote::Menu::None
			|| (self.asking_dpi.is_none() && !state.remote_peers().is_empty());
		if state.demo || !wanted {
			return;
		}
		let (send, answer) = mpsc::sync_channel(1);
		let wake = ctx.clone();
		self.asking_dpi = Some((Instant::now(), answer));
		// A thread that did not start leaves the DPI as it was.
		let _ = std::thread::Builder::new()
			.name("mouse-dpi".into())
			.spawn(move || {
				let _ = send.send(platform::mouse_dpi::read());
				wake.request_repaint();
			});
	}

	/// Reads this PC's mouse on its own thread while it steers the other one: each motion
	/// leaves within about two milliseconds instead of with the window's next frame, and in
	/// the mouse's own counts, which the two PCs' DPI then match.
	fn sync_mouse(&mut self, ui: &mut ui::MessagingUi, demo: bool) {
		let steering = match (&self.session, ui.remote.viewing()) {
			(
				Some(Session {
					stage: Stage::Viewing(viewer),
					..
				}),
				Some(viewing),
			) => {
				let mouse = matches!(
					viewing.permission,
					Some(Permission::Mouse | Permission::Full)
				);
				Some((viewer, viewing)).filter(|(_, viewing)| viewing.capturing && mouse && !demo)
			}
			_ => None,
		};
		let Some((viewer, viewing)) = steering else {
			self.mouse_failed = false;
			// Its thread first: nothing may go down there after this lets everything up.
			if let Some(mouse) = self.mouse.take() {
				drop(mouse.thread);
				let ups = lock(&mouse.steer)
					.held
					.iter()
					.map(|&button| net::Input::Button {
						button,
						down: false,
					})
					.collect::<Vec<_>>();
				lock(&mouse.viewer).send(&ups);
			}
			if let Some(viewing) = ui.remote.viewing() {
				viewing.direct = false;
			}
			return;
		};
		if self.mouse.is_none() && !self.mouse_failed {
			let mut steer = Steer::new(viewing.area, viewing.scale);
			steer.relative = viewing.relative;
			steer.held = viewing.held.drain(..).map(button).collect();
			let steer = Arc::new(Mutex::new(steer));
			let (shared, to) = (steer.clone(), viewer.clone());
			let started = RawMouse::start(move |events| {
				// Another window's clicks are its own; the interface lets go of what is held.
				if !raw_mouse::in_front() {
					return;
				}
				let mut steer = lock(&shared);
				let pointer = raw_mouse::pointer();
				let inputs = steer.inputs(events, pointer);
				if let Some(place) = steer.pinned()
					&& pointer != Some(place)
				{
					raw_mouse::place(place);
				}
				let viewer = lock(&to);
				// Motion repeats itself with the next; everything else has to arrive.
				let motion = events
					.iter()
					.all(|event| matches!(event, MouseEvent::Motion { .. }));
				if motion && !events.is_empty() {
					viewer.send_motion(&inputs);
				} else {
					viewer.send(&inputs);
				}
			});
			match started {
				Ok(thread) => {
					self.mouse = Some(Mouse {
						thread,
						steer,
						viewer: viewer.clone(),
					});
				}
				Err(error) => {
					self.mouse_failed = true;
					client_core::journal::note("remote", format!("raw mouse: {error}"));
				}
			}
		}
		viewing.direct = self.mouse.is_some();
		if let Some(mouse) = &self.mouse {
			let mut steer = lock(&mouse.steer);
			steer.area = viewing.area;
			steer.relative = viewing.relative;
			steer.settled = viewing.settled;
			steer.scale = viewing.scale;
			viewing.dragging = !steer.held.is_empty();
		}
	}

	/// Tells the controller, now and then, that a click or key did not get through.
	fn notify_refusals(&mut self, ui: &mut ui::MessagingUi) {
		let Some(Session {
			stage: Stage::Viewing(viewer),
			name,
			refusals,
			..
		}) = &mut self.session
		else {
			return;
		};
		let status = lock(viewer).status();
		for ((seen, shown), (count, text)) in refusals.iter_mut().zip([
			(
				status.refused_own,
				"Leech on {name}'s PC ignores your clicks, so their call stays theirs. It moves out of your way",
			),
			(
				status.refused_elevated,
				"That app runs as administrator, and {name}'s PC did not allow those this time",
			),
			(
				status.refused_power,
				"You can't turn off {name}'s PC from here. Only {name} can",
			),
		]) {
			if count == *seen {
				continue;
			}
			*seen = count;
			if shown.is_none_or(|at| at.elapsed() >= NOTICE_EVERY) {
				*shown = Some(Instant::now());
				ui.toasts
					.push(ui::design::Level::Info, text.replace("{name}", name));
			}
		}
	}

	/// Sends the pointer input this frame collected at once, rather than with the next frame.
	pub fn flush_input(&mut self, ui: &mut ui::MessagingUi) {
		let (
			Some(Session {
				stage: Stage::Viewing(viewer),
				..
			}),
			Phase::Viewing(viewing),
		) = (&self.session, &mut ui.remote.phase)
		else {
			return;
		};
		if viewing.inputs.is_empty() {
			return;
		}
		let inputs = std::mem::take(&mut viewing.inputs)
			.into_iter()
			.map(input)
			.collect::<Vec<_>>();
		lock(viewer).send(&inputs);
	}

	/// Windows drops a keyboard hook without a word once it was too slow for it, which happens
	/// while other programs start or a game loads. So it is renewed each time control comes back
	/// to the front, and when a key reaches the window that the hook should have taken.
	fn hook_is_stale(&mut self, ctx: &egui::Context) -> bool {
		let (viewing, switching) = {
			let shared = lock(&self.shared);
			let viewing = matches!(shared.mode, Mode::View { keyboard: true, .. });
			(viewing, shared.switching.is_some())
		};
		if !viewing {
			self.hooked = None;
			return false;
		}
		let Some(since) = self.hooked else {
			self.hooked = Some(Instant::now());
			return self.hook.is_some();
		};
		let missed = !switching
			&& since.elapsed() >= HOOK_EVERY
			&& raw_mouse::in_front()
			&& ctx.input(|input| {
				input.events.iter().any(|event| {
					matches!(event, egui::Event::Key { key, pressed: true, .. }
						// This PC gets these too.
						if !matches!(key, egui::Key::Tab | egui::Key::AltLeft | egui::Key::AltRight))
				})
			});
		if missed {
			self.hooked = Some(Instant::now());
			client_core::journal::note("remote", "keyboard hook renewed".to_owned());
		}
		missed
	}

	/// Keeps one keyboard hook while anything needs it, in the mode the phase calls for, and
	/// takes what it caught.
	fn sync_hook(&mut self, ui: &mut ui::MessagingUi, ctx: &egui::Context, demo: bool) {
		let remote = &mut ui.remote;
		let key = |key: &Option<ui::remote::Key>| key.as_ref().map(|key| (key.scan, key.extended));
		let mut viewer = None;
		let mode = match (&remote.phase, &self.session) {
			_ if remote.binding.is_some() => Mode::Bind,
			(Phase::Hosting { .. }, session) => Mode::Host {
				pause: key(&remote.keys.pause),
				take_over: key(&remote.keys.take_over),
				hand: match session {
					Some(Session {
						stage: Stage::Hosting(host),
						..
					}) => Some(host.hand()),
					_ => None,
				},
			},
			(
				Phase::Viewing(viewing),
				Some(Session {
					stage: Stage::Viewing(steered),
					..
				}),
			) if viewing.capturing => {
				viewer = Some(steered.clone());
				Mode::View {
					overlay: key(&remote.keys.overlay),
					keyboard: matches!(
						viewing.permission,
						Some(Permission::Keyboard | Permission::Full)
					),
				}
			}
			(Phase::Viewing(_), _) => Mode::Watch {
				overlay: key(&remote.keys.overlay),
			},
			_ => Mode::Pass,
		};
		// The offline preview never hooks the keyboard: it runs beside other work.
		let needed = !demo
			&& (remote.binding.is_some()
				|| matches!(remote.phase, Phase::Hosting { .. } | Phase::Viewing(_)));
		let caught = {
			let mut shared = lock(&self.shared);
			// Leaving control lifts every key the other PC holds.
			let still_viewing = matches!(mode, Mode::View { keyboard: true, .. });
			if !still_viewing && !shared.forwarded.is_empty() {
				if let Some(viewer) = &shared.viewer {
					let ups = shared
						.forwarded
						.iter()
						.map(|&(scan, extended)| net::Input::Key {
							scan,
							extended,
							down: false,
						})
						.collect::<Vec<_>>();
					lock(viewer).send(&ups);
				}
				shared.forwarded.clear();
			}
			// Binding switches itself off after the first key; do not switch it back on.
			if !(matches!(mode, Mode::Bind)
				&& shared
					.caught
					.iter()
					.any(|caught| matches!(caught, Caught::Bound(..) | Caught::CancelBind)))
			{
				shared.mode = mode;
				shared.viewer = viewer;
			}
			std::mem::take(&mut shared.caught)
		};
		if self.hook_is_stale(ctx) {
			// Its thread may be waiting for the shared state: not under that lock.
			self.hook = None;
			lock(&self.shared).swallowed.clear();
		}
		if needed && self.hook.is_none() && !self.hook_failed {
			let shared = self.shared.clone();
			let wake = ctx.clone();
			match Hook::start(move |event| filter(&shared, &wake, event)) {
				Ok(hook) => self.hook = Some(hook),
				Err(error) => {
					self.hook_failed = true;
					ui.toasts.push(
						ui::design::Level::Warning,
						format!("{error}: remote control keys only work while Leech has focus"),
					);
				}
			}
		} else if !needed {
			// Tried again the next time a key is needed.
			self.hook_failed = false;
			if self.hook.take().is_some() {
				lock(&self.shared).swallowed.clear();
			}
		}
		// Windows keeps Leech's hook from seeing keys while an admin app has focus; the helper
		// catches the host's there. Not while a key is bound: it may be one of them.
		if let Some(Session {
			stage: Stage::Hosting(host),
			elevation,
			..
		}) = &mut self.session
		{
			let keys = [&remote.keys.pause, &remote.keys.take_over].map(key);
			elevation.watch(
				host,
				if remote.binding.is_some() {
					[None; 2]
				} else {
					keys
				},
			);
		}
		// A key pressed in Leech itself, which the hook did not catch.
		if let Some((scan, extended)) = remote.typed.take() {
			remote.bound(ui::remote::Key {
				scan,
				extended,
				name: platform::keyboard_hook::key_name(scan, extended),
			});
		}
		// The mode above came before these keys: one more frame sets the one they leave.
		if !caught.is_empty() {
			ctx.request_repaint();
		}
		for caught in caught {
			match caught {
				Caught::Bound(scan, extended) => remote.bound(ui::remote::Key {
					scan,
					extended,
					name: platform::keyboard_hook::key_name(scan, extended),
				}),
				Caught::CancelBind => remote.binding = None,
				Caught::Pause => {
					if let Some(text) = remote.toggle_pause() {
						ui.toasts.push(ui::design::Level::Info, text);
					}
				}
				// Leech comes back; the other side stays as it is.
				Caught::Minimize => {
					if let Some(viewing) = remote.viewing() {
						viewing.full = false;
					}
				}
				Caught::Overlay => {
					remote.overlay_hidden = !remote.overlay_hidden;
					remote.keys_changed = true;
				}
			}
		}
	}
}

/// The host's own pointer as they set it up, for the interface to draw.
fn pointer_texture(
	ctx: &egui::Context,
	shape: &platform::peer_cursor::Shape,
) -> ui::remote::Pointer {
	let pixels = shape
		.pixels
		.iter()
		.map(|pixel| {
			let [blue, green, red, alpha] = pixel.to_le_bytes();
			egui::Color32::from_rgba_premultiplied(red, green, blue, alpha)
		})
		.collect();
	let size = [shape.width as usize, shape.height as usize];
	ui::remote::Pointer {
		texture: ctx.load_texture(
			"remote-pointer",
			egui::ColorImage::new(size, pixels),
			egui::TextureOptions::LINEAR,
		),
		hot: egui::vec2(shape.hot.0 as f32, shape.hot.1 as f32),
	}
}

/// This PC's pointer looks like the cursor on the other one.
fn cursor_icon(look: u8) -> egui::CursorIcon {
	use platform::peer_cursor::{LOOKS, Look};
	match LOOKS.get(usize::from(look)).copied().unwrap_or(Look::Arrow) {
		Look::Arrow => egui::CursorIcon::Default,
		Look::Text => egui::CursorIcon::Text,
		Look::Hand => egui::CursorIcon::PointingHand,
		Look::Vertical => egui::CursorIcon::ResizeVertical,
		Look::Horizontal => egui::CursorIcon::ResizeHorizontal,
		Look::Falling => egui::CursorIcon::ResizeNwSe,
		Look::Rising => egui::CursorIcon::ResizeNeSw,
		Look::All => egui::CursorIcon::Move,
		Look::Wait => egui::CursorIcon::Wait,
		Look::Progress => egui::CursorIcon::Progress,
		Look::No => egui::CursorIcon::NotAllowed,
		Look::Cross => egui::CursorIcon::Crosshair,
		Look::Help => egui::CursorIcon::Help,
	}
}

#[cfg(feature = "demo")]
impl Remote {
	/// `--demo --demo-call --demo-remote=<phase>`: one phase with the call's peer, for
	/// screenshots, without any signal, connection or hook. Phases: menu, who, keys, waiting,
	/// setting-up, incoming, answer, setup, key, warning, hosting, access, access-paused,
	/// access-away, opening, viewing, paused, taken, stage, viewer-menu.
	fn demo(&mut self, ui: &mut ui::MessagingUi, state: &State, ctx: &egui::Context) {
		use ui::remote::{Menu, Step};
		if !state.demo {
			return;
		}
		if self.demo.is_some() {
			// Their pointer moves, so the name beside it shows.
			if let Phase::Viewing(viewing) = &mut ui.remote.phase
				&& viewing.their_pointer.is_some()
			{
				let (y, x) = (ui::remote::clock() as f32).sin_cos();
				viewing.their_pointer = Some((0.62 + 0.03 * x, 0.44 + 0.05 * y));
			}
			return;
		}
		let Some(which) =
			std::env::args().find_map(|arg| arg.strip_prefix("--demo-remote=").map(str::to_owned))
		else {
			return;
		};
		// `waiting-red` and the like: a mouse that does not say its DPI.
		let (which, silent) = match which.strip_suffix("-red") {
			Some(which) => (which.to_owned(), true),
			None => (which, false),
		};
		// Once the app has settled: one moves, the other may find the window minimized.
		if matches!(which.as_str(), "opening" | "incoming") && ui::remote::clock() < 6.0 {
			ctx.request_repaint();
			return;
		}
		// A synthetic desktop: a gradient with a taskbar and a window.
		let (width, height) = (1920usize, 1080usize);
		let mut pixels = vec![egui::Color32::BLACK; width * height];
		for (i, pixel) in pixels.iter_mut().enumerate() {
			let (x, y) = (i % width, i / width);
			let window = (400..1500).contains(&x) && (180..820).contains(&y);
			*pixel = if y >= height - 48 {
				egui::Color32::from_rgb(24, 26, 32)
			} else if window && y < 220 {
				egui::Color32::from_rgb(44, 48, 58)
			} else if window {
				egui::Color32::from_rgb(232, 234, 240)
			} else {
				egui::Color32::from_rgb(
					(30 + x * 60 / width) as u8,
					(60 + y * 50 / height) as u8,
					(120 + x * 80 / width) as u8,
				)
			};
		}
		let texture = ctx.load_texture(
			"remote-demo",
			egui::ColorImage::new([width, height], pixels),
			egui::TextureOptions::LINEAR,
		);
		let peer = Id(2);
		let name = peer_name(state, peer);
		let now = ui::remote::clock();
		let grant = Grant::default();
		let setup = |step| Phase::Setup {
			peer,
			name: name.clone(),
			step,
			grant,
		};
		let viewing = |paused: bool, connected: bool, started: bool, full: bool| {
			let mut viewing = Viewing::new(peer, name.clone());
			viewing.texture = connected.then(|| egui::load::SizedTexture::from_handle(&texture));
			viewing.screen = [1920, 1080];
			viewing.connected = connected;
			viewing.started = started;
			viewing.paused = paused;
			viewing.full = full;
			viewing.permission = Some(Permission::Full);
			viewing.dpi = Some(800);
			viewing.shown = started;
			viewing.their_pointer = Some((0.62, 0.44));
			viewing.their_shape =
				platform::peer_cursor::own_pointer().map(|shape| pointer_texture(ctx, &shape));
			Phase::Viewing(Box::new(viewing))
		};
		let hosting = |paused: bool, away: bool| Phase::Hosting {
			peer,
			name: name.clone(),
			grant: Grant { paused, ..grant },
			connected: true,
			away,
		};
		let (phase, dialog, menu) = match which.as_str() {
			"menu" => (Phase::Idle, false, Menu::Access),
			"who" => (Phase::Idle, false, Menu::Who),
			"keys" => (Phase::Idle, false, Menu::Manage),
			"waiting" => (
				Phase::Waiting {
					peer,
					name: name.clone(),
					since: now,
					connecting: false,
				},
				true,
				Menu::None,
			),
			"setting-up" => (viewing(false, true, false, false), true, Menu::None),
			"incoming" | "answer" => (
				Phase::Incoming {
					peer,
					name: name.clone(),
					give: false,
					since: now,
					opened: which == "answer",
				},
				true,
				Menu::None,
			),
			"setup" => (setup(Step::Permission), true, Menu::None),
			"key" => (setup(Step::Key), true, Menu::None),
			"warning" => (setup(Step::Warning), true, Menu::None),
			"hosting" => (hosting(false, false), false, Menu::None),
			"access" => (hosting(false, false), false, Menu::Manage),
			"access-paused" => (hosting(true, false), false, Menu::Manage),
			"access-away" => (hosting(false, true), false, Menu::Manage),
			"opening" => {
				let mut phase = viewing(false, true, true, false);
				if let Phase::Viewing(viewing) = &mut phase {
					viewing.open(None);
				}
				(phase, true, Menu::None)
			}
			"viewing" => (viewing(false, true, true, true), false, Menu::None),
			"paused" => (viewing(true, true, true, true), false, Menu::None),
			"taken" => {
				let mut phase = viewing(true, true, true, true);
				if let Phase::Viewing(viewing) = &mut phase {
					viewing.taken = true;
				}
				(phase, false, Menu::None)
			}
			"stage" => (viewing(false, true, true, false), false, Menu::None),
			"viewer-menu" => (viewing(false, true, true, false), false, Menu::Manage),
			_ => return,
		};
		if matches!(
			which.as_str(),
			"key" | "warning" | "access" | "access-paused" | "keys"
		) {
			ui.remote.keys.pause = Some(ui::remote::Key {
				scan: 0x42,
				extended: false,
				name: "F8".into(),
			});
		}
		if matches!(which.as_str(), "access" | "access-paused" | "keys") {
			ui.remote.keys.take_over = Some(ui::remote::Key {
				scan: 0x43,
				extended: false,
				name: "F9".into(),
			});
		}
		ui.remote.phase = phase;
		ui.remote.mouse.found = (!silent).then_some(1600);
		ui.remote.dialog = dialog;
		ui.remote.menu = menu;
		ui.remote.windowed = true;
		self.demo = Some(texture);
	}
}

/// Runs on the hook thread for every key. Returns whether this PC must not see it.
fn filter(shared: &Mutex<Shared>, wake: &egui::Context, event: KeyEvent) -> bool {
	let mut shared = lock(shared);
	let held = platform::keyboard_hook::held;
	let (swallow, inputs) = decide(&mut shared, &event, raw_mouse::in_front(), held);
	if !shared.caught.is_empty() {
		wake.request_repaint();
	}
	if !inputs.is_empty()
		&& let Some(viewer) = &shared.viewer
	{
		lock(viewer).send(&inputs);
	}
	swallow
}

/// Whether this PC must not see `event`, and what the other PC gets for it. `front` is whether
/// a window of Leech's has the keyboard, `held` whether a virtual key is down on this PC.
fn decide(
	shared: &mut Shared,
	event: &KeyEvent,
	front: bool,
	held: impl Fn(u16) -> bool,
) -> (bool, Vec<net::Input>) {
	const PASS: (bool, Vec<net::Input>) = (false, Vec::new());
	let press = |(scan, extended): (u16, bool), down| net::Input::Key {
		scan,
		extended,
		down,
	};
	let key = (event.scan, event.extended);
	// Its up can pass the hook by: Windows calls none while a program running as administrator
	// or the lock screen has the keyboard. Every later key would stay on this PC.
	if shared.switching.is_some_and(|vk| !held(vk)) {
		shared.switching = None;
	}
	if !event.down {
		if shared.taking.as_ref().is_some_and(|(held, _)| *held == key)
			&& let Some((_, hand)) = shared.taking.take()
		{
			hand.hold(false);
		}
		if event.vk == VK_ESCAPE {
			shared.escape_at = None;
		}
		if shared.switching == Some(event.vk) {
			shared.switching = None;
		}
		// Alt went to both PCs: its up is the other one's too, and still this one's.
		let mut ups = Vec::new();
		let sent = replayed(event);
		if let Some(index) = shared.forwarded.iter().position(|held| Some(*held) == sent) {
			ups.push(press(shared.forwarded.swap_remove(index), false));
		}
		let swallowed = shared.swallowed.iter().position(|held| *held == key);
		if let Some(index) = swallowed {
			shared.swallowed.swap_remove(index);
		}
		return (swallowed.is_some(), ups);
	}
	// The controller's keys replayed on this PC never count as this PC's own; other
	// injected keys (remappers, on-screen keyboards) do.
	if event.injected && event.extra == platform::remote_input::INJECTED_MARK {
		return PASS;
	}
	let repeat = shared.swallowed.contains(&key);
	let mut inputs = Vec::new();
	let caught = match &shared.mode {
		// Holding Escape left control: its repeats stay out of Leech until it goes up.
		Mode::Pass => return (repeat && event.vk == VK_ESCAPE, inputs),
		Mode::Bind => {
			shared.mode = Mode::Pass;
			Some(if event.vk == VK_ESCAPE {
				Caught::CancelBind
			} else {
				Caught::Bound(key.0, key.1)
			})
		}
		Mode::Host {
			pause,
			take_over,
			hand,
		} => {
			if *take_over == Some(key) {
				// Straight from this thread, so the controller stops at once.
				if let Some(hand) = hand
					&& shared.taking.is_none()
				{
					hand.hold(true);
					shared.taking = Some((key, hand.clone()));
				}
				None
			} else if *pause == Some(key) {
				(!repeat).then_some(Caught::Pause)
			} else {
				return PASS;
			}
		}
		Mode::Watch { overlay } if front && *overlay == Some(key) => {
			(!repeat).then_some(Caught::Overlay)
		}
		Mode::Watch { .. } => return PASS,
		// Another window has the keyboard, or is being switched to: it is this PC's.
		Mode::View { .. } if !front || shared.switching.is_some() => return PASS,
		Mode::View { overlay, keyboard } => {
			let alt = shared.forwarded.iter().position(|(scan, _)| *scan == ALT);
			if event.vk == VK_LWIN || event.vk == VK_RWIN {
				shared.switching = Some(event.vk);
				return PASS;
			} else if let Some(index) = alt
				&& event.vk == VK_TAB
			{
				// Windows switch on this PC. Over there Alt goes up again, unnoticed.
				let alt = shared.forwarded.swap_remove(index);
				shared.switching = Some(if alt.1 { VK_RMENU } else { VK_LMENU });
				return (
					false,
					vec![
						press((F24, false), true),
						press((F24, false), false),
						press(alt, false),
					],
				);
			} else if event.vk == VK_ESCAPE
				&& (!*keyboard
					|| shared
						.escape_at
						.is_some_and(|at| at.elapsed() >= LEAVE_AFTER))
			{
				// With the keyboard there a tap goes there and holding leaves; without it a
				// tap leaves. Repeats after leaving ask again, which changes nothing.
				(!repeat || *keyboard).then_some(Caught::Minimize)
			} else if *overlay == Some(key) {
				(!repeat).then_some(Caught::Overlay)
			} else if *keyboard {
				if let Some(sent) = replayed(event) {
					inputs.push(press(sent, true));
					if !shared.forwarded.contains(&sent) {
						shared.forwarded.push(sent);
					}
				}
				// This PC sees its own Alt too, for Alt+Tab.
				if event.vk == VK_LMENU || event.vk == VK_RMENU {
					return (false, inputs);
				}
				if event.vk == VK_ESCAPE && !repeat {
					shared.escape_at = Some(Instant::now());
				}
				None
			} else {
				return PASS;
			}
		}
	};
	if !repeat && shared.swallowed.len() < 64 {
		shared.swallowed.push(key);
	}
	shared.caught.extend(caught);
	(true, inputs)
}

/// The code that presses this key when replayed on the other PC. Windows reports Right Shift and
/// Num Lock as extended, but replays them only without that. `None` for what a scan code cannot
/// press: Pause would come out as Num Lock, and the Ctrl that comes with AltGr is made up by this
/// PC's layout (the other one adds its own).
fn replayed(event: &KeyEvent) -> Option<(u16, bool)> {
	match event.vk {
		VK_RSHIFT | VK_NUMLOCK => Some((event.scan, false)),
		VK_PAUSE => None,
		_ if event.scan == 0 || event.scan > 0xFF => None,
		_ => Some((event.scan, event.extended)),
	}
}

/// Runs on the helper's thread: the host's keys, caught while an admin app has focus.
fn host_key(shared: &Mutex<Shared>, wake: &egui::Context, key: HostKey) {
	let mut shared = lock(shared);
	match key {
		HostKey::Pause => {
			shared.caught.push(Caught::Pause);
			wake.request_repaint();
		}
		HostKey::TakeOver(true) => {
			if let Mode::Host {
				take_over: Some(key),
				hand: Some(hand),
				..
			} = &shared.mode
				&& shared.taking.is_none()
			{
				hand.hold(true);
				shared.taking = Some((*key, hand.clone()));
			}
		}
		HostKey::TakeOver(false) => {
			if let Some((_, hand)) = shared.taking.take() {
				hand.hold(false);
			}
		}
	}
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
	mutex
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn gather(id: u64, ctx: &egui::Context, runtime: &tokio::runtime::Handle) -> Gathered {
	allow_through_firewall();
	let (send, receive) = mpsc::sync_channel(1);
	let wake = ctx.clone();
	runtime.spawn(async move {
		let _ = send.send(Endpoint::gather(id).await);
		wake.request_repaint();
	});
	receive
}

/// Once per run, at the first remote control: makes sure Windows Firewall lets the other PC's
/// datagrams in even from a port this PC never sent to (its NAT may pick a new one per
/// destination). When no rule does, Windows asks for administrator approval once; remote
/// control goes on either way. Demo builds never ask.
fn allow_through_firewall() {
	#[cfg(not(feature = "demo"))]
	{
		static ONCE: std::sync::Once = std::sync::Once::new();
		ONCE.call_once(|| {
			let _ = std::thread::Builder::new()
				.name("firewall".into())
				.spawn(|| {
					use platform::firewall::Inbound;
					let outcome = match platform::firewall::allow_inbound_udp() {
						Inbound::Allowed => "already allows remote control",
						Inbound::Added => "rule added",
						Inbound::Declined => "administrator approval declined",
						Inbound::Failed => "rule could not be added",
					};
					client_core::journal::note("remote", format!("firewall {outcome}"));
				});
		});
	}
}

fn config(grant: Grant, dpi: Option<u16>) -> HostConfig {
	HostConfig {
		permission: grant.permission.map(|permission| match permission {
			Permission::Keyboard => net::Permission::Keyboard,
			Permission::Mouse => net::Permission::Mouse,
			Permission::Full => net::Permission::Full,
		}),
		paused: grant.paused,
		audio: grant.audio,
		dpi,
	}
}

fn button(button: MouseButton) -> net::MouseButton {
	match button {
		MouseButton::Left => net::MouseButton::Left,
		MouseButton::Right => net::MouseButton::Right,
		MouseButton::Middle => net::MouseButton::Middle,
		MouseButton::Back => net::MouseButton::Back,
		MouseButton::Forward => net::MouseButton::Forward,
	}
}

fn input(input: MouseInput) -> net::Input {
	match input {
		MouseInput::Move { x, y, dx, dy } => net::Input::Move { x, y, dx, dy },
		MouseInput::Button {
			button: pressed,
			down,
		} => net::Input::Button {
			button: button(pressed),
			down,
		},
		// winit inverts Windows' sideways wheel (left is positive there); upward agrees.
		MouseInput::Wheel { dx, dy } => net::Input::Wheel { dx: -dx, dy },
	}
}

/// Why a running session ended, for a toast; `{name}` is the other person.
fn end_text(end: End, host: bool) -> &'static str {
	match (end, host) {
		(End::ByHost, true) | (End::ByViewer, false) => "Remote control ended",
		(End::ByHost, false) => "{name} ended remote control",
		(End::ByViewer, true) => "{name} stopped controlling your PC",
		(End::Declined, _) => "{name} declined remote control",
		(End::Lost, _) => "Remote control lost the connection to {name}",
		(End::Failed(error), _) => error,
	}
}

pub(crate) fn peer_name(state: &State, user: Id) -> String {
	let Some(call) = state.voice.active.as_ref() else {
		return "Someone".to_owned();
	};
	state
		.channels
		.iter()
		.find(|channel| channel.id == call.channel)
		.and_then(|channel| {
			channel
				.recipients
				.iter()
				.find(|recipient| recipient.id == user)
		})
		.or_else(|| {
			state
				.voice
				.roster
				.iter()
				.find(|entry| entry.channel == call.channel && entry.participant.user == user)
				.and_then(|entry| entry.member.as_ref())
				.map(|member| &member.user)
		})
		.map_or_else(|| "Someone".to_owned(), |user| user.name.clone())
}

#[cfg(test)]
mod tests {
	use super::*;

	fn event(vk: u16, scan: u16, extended: bool) -> KeyEvent {
		KeyEvent {
			scan,
			extended,
			vk,
			down: true,
			injected: false,
			extra: 0,
		}
	}

	/// Presses (or lets go of) `key` and says whether this PC missed it and what the other
	/// one got, as (scan code, down).
	fn tap(shared: &mut Shared, key: KeyEvent, down: bool) -> (bool, Vec<(u16, bool)>) {
		let (swallow, inputs) = decide(shared, &KeyEvent { down, ..key }, true, |_| true);
		let sent = inputs.iter().map(|input| match input {
			net::Input::Key { scan, down, .. } => (*scan, *down),
			_ => unreachable!("only keys come from keys"),
		});
		(swallow, sent.collect())
	}

	#[test]
	fn switching_windows_stays_on_this_pc_and_lets_go_over_there() {
		let mut shared = Shared {
			mode: Mode::View {
				overlay: None,
				keyboard: true,
			},
			..Shared::default()
		};
		let (w, alt, tab, windows) = (
			event(0x57, 0x11, false),
			event(VK_LMENU, ALT, false),
			event(VK_TAB, 0x0F, false),
			event(VK_LWIN, 0x5B, true),
		);
		// A key, and Tab alone, are the other PC's; nothing here sees them.
		for key in [w, tab] {
			assert_eq!(tap(&mut shared, key, true), (true, vec![(key.scan, true)]));
			assert_eq!(
				tap(&mut shared, key, false),
				(true, vec![(key.scan, false)])
			);
		}
		// Alt goes to both: Alt+F4 is still the other PC's, up and all.
		assert_eq!(tap(&mut shared, alt, true), (false, vec![(ALT, true)]));
		assert!(tap(&mut shared, event(0x73, 0x3E, false), true).0);
		assert_eq!(tap(&mut shared, alt, false), (false, vec![(ALT, false)]));
		assert!(tap(&mut shared, event(0x73, 0x3E, false), false).0);
		// With Tab it is this PC's alone, until it goes up.
		tap(&mut shared, alt, true);
		assert_eq!(
			tap(&mut shared, tab, true),
			(false, vec![(F24, true), (F24, false), (ALT, false)])
		);
		assert!(shared.forwarded.is_empty());
		for (key, down) in [(tab, false), (tab, true), (tab, false), (alt, false)] {
			assert_eq!(tap(&mut shared, key, down), (false, vec![]));
		}
		// So is everything with the Windows key, which no longer ends control.
		for (key, down) in [(windows, true), (w, true), (w, false), (windows, false)] {
			assert_eq!(tap(&mut shared, key, down), (false, vec![]));
		}
		assert!(shared.caught.is_empty() && shared.swallowed.is_empty());
		assert_eq!(tap(&mut shared, w, true), (true, vec![(0x11, true)]));
		// Another window in front: the key is its own, but one already down there goes up.
		let pressed = decide(&mut shared, &event(0x41, 0x1E, false), false, |_| true);
		assert!(!pressed.0 && pressed.1.is_empty());
		let up = decide(&mut shared, &KeyEvent { down: false, ..w }, false, |_| true);
		assert!(up.0 && up.1.len() == 1 && shared.forwarded.is_empty());
		// The Windows key went up where no hook hears it (an admin app): keys go there again.
		tap(&mut shared, windows, true);
		assert!(!tap(&mut shared, w, true).0);
		let back = decide(&mut shared, &w, true, |_| false);
		assert!(back.0 && back.1.len() == 1 && shared.switching.is_none());
	}

	#[test]
	fn the_mouse_steers_the_other_screen_in_its_own_counts() {
		use net::{Input, MouseButton::Left};
		let area = egui::Rect::from_min_size(egui::pos2(100.0, 0.0), egui::vec2(1000.0, 500.0));
		let mut steer = Steer::new(area, 0.5);
		let motion = |dx, dy| [MouseEvent::Motion { dx, dy }];
		let button = |down| [MouseEvent::Button { button: Left, down }];
		let at = |x, y, dx, dy| Input::Move { x, y, dx, dy };
		let middle = Some((600, 250));
		// Half a count is kept, not lost: three single counts make two of theirs at most.
		let moved = (0..4)
			.map(|_| match steer.inputs(&motion(1, 0), middle)[..] {
				[Input::Move { x, y, dx, .. }] => {
					assert_eq!((x, y), (0.5, 0.5));
					dx
				}
				_ => panic!("one move"),
			})
			.sum::<i32>();
		assert_eq!(moved, 2);
		// A click lands where the pointer is.
		assert_eq!(
			steer.inputs(&button(true), middle),
			[
				at(0.5, 0.5, 0, 0),
				Input::Button {
					button: Left,
					down: true
				}
			]
		);
		// Dragging goes on past the edge; after letting go there it stays, without clicks.
		assert_eq!(
			steer.inputs(&motion(-20, 0), Some((20, 250))),
			[at(0.0, 0.5, -10, 0)]
		);
		assert_eq!(steer.inputs(&button(false), Some((20, 250))).len(), 2);
		assert!(steer.held.is_empty());
		assert!(steer.inputs(&motion(-20, 0), Some((20, 250))).is_empty());
		assert!(steer.inputs(&button(true), None).is_empty() && steer.held.is_empty());
		assert!(steer.inputs(&[], None).is_empty());
		// In a game only the motion counts, wherever the pointer is.
		steer.relative = true;
		assert_eq!(
			steer.inputs(&motion(0, 8), Some((20, 250))),
			[at(0.0, 0.5, 0, 4)]
		);
		assert_eq!(steer.inputs(&button(true), None).len(), 2);
	}

	#[test]
	fn the_journal_says_how_smoothly_their_pointer_moved() {
		let mut pace = Pace::default();
		let start = Instant::now();
		// Three places came in for each one drawn, after one that was there before.
		for step in 0..4_u16 {
			let now = start + Duration::from_millis(2) * u32::from(step);
			pace.draw(
				Some((f32::from(step) / 8.0, 0.5)),
				1 + 3 * u32::from(step),
				now,
			);
			// Standing still is no stop.
			pace.draw(
				Some((f32::from(step) / 8.0, 0.5)),
				1 + 3 * u32::from(step),
				now,
			);
		}
		assert_eq!((pace.came, pace.drawn), (9, 3));
		assert!(pace.summary().is_none(), "too short to say anything");
		(pace.moving, pace.stops) = (Duration::from_secs(3), 2);
		assert_eq!(
			pace.summary().as_deref(),
			Some(
				"their pointer moved for 3 s: 3 places a second came in, 1 were drawn, 2 stops over 40 ms"
			)
		);
	}

	#[test]
	fn turning_the_view_leaves_the_pointer_where_it_began() {
		let area = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 500.0));
		let mut steer = Steer::new(area, 1.0);
		let button = |down| {
			[MouseEvent::Button {
				button: net::MouseButton::Right,
				down,
			}]
		};
		let moved = [MouseEvent::Motion { dx: 9, dy: 0 }];
		let here = |x, dx| net::Input::Move {
			x,
			y: 0.5,
			dx,
			dy: 0,
		};
		steer.inputs(&moved, Some((100, 250)));
		steer.inputs(&button(true), Some((500, 250)));
		assert_eq!(steer.inputs(&moved, Some((600, 250))), [here(0.6, 9)]);
		assert!(steer.pinned().is_none());
		// The game there took the mouse: back to where the button went down, until it is up.
		steer.relative = true;
		assert_eq!(steer.pinned(), Some((500, 250)));
		assert_eq!(steer.inputs(&moved, Some((700, 250))), [here(0.5, 9)]);
		steer.inputs(&button(false), Some((500, 250)));
		assert!(steer.pinned().is_none());
		// Without a button only once it lasts, and then where the pointer was by then.
		steer.inputs(&moved, Some((300, 250)));
		steer.settled = true;
		assert_eq!(steer.inputs(&moved, Some((400, 250))), [here(0.3, 9)]);
		steer.relative = false;
		assert_eq!(steer.inputs(&moved, Some((400, 250))), [here(0.4, 9)]);
	}

	#[test]
	fn keys_are_replayed_the_way_windows_takes_them() {
		for (name, reported, sent) in [
			("W", event(0x57, 0x11, false), Some((0x11, false))),
			("Up", event(0x26, 0x48, true), Some((0x48, true))),
			("Right Ctrl", event(0xA3, 0x1D, true), Some((0x1D, true))),
			("Left Shift", event(0xA0, 0x2A, false), Some((0x2A, false))),
			(
				"Right Shift",
				event(VK_RSHIFT, 0x36, true),
				Some((0x36, false)),
			),
			(
				"Num Lock",
				event(VK_NUMLOCK, 0x45, true),
				Some((0x45, false)),
			),
			("Pause", event(VK_PAUSE, 0x45, false), None),
			("AltGr's Ctrl", event(0xA2, 0x21D, false), None),
			("no scan code", event(0x57, 0, false), None),
		] {
			assert_eq!(replayed(&reported), sent, "{name}");
		}
	}
}
