//! Remote-control input on the host: the viewer's mouse and keyboard are replayed with
//! SendInput. The injector tracks what it holds, so a pause, a permission change or a lost
//! packet never leaves a key or button down.
#![allow(unsafe_code)]

pub mod helper;
pub use helper::Helper;

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Tags every event this module injects, so this PC's own keyboard hook can tell the
/// controller's keys from other injected ones (remappers, on-screen keyboards).
pub const INJECTED_MARK: usize = 0x4C45_4543;
/// This PC's own press or wheel step, sent again after the cursor came home for it.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) const REPLAY_MARK: usize = INJECTED_MARK + 1;
/// The opposite of this PC's own motion, for games that read the mouse themselves.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) const UNDO_MARK: usize = INJECTED_MARK + 2;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Input {
	/// Absolute position as a fraction (0..=1) of the host's captured screen, plus the raw
	/// mouse delta in device counts since the last move (for games with a captured mouse).
	Move {
		x: f32,
		y: f32,
		dx: i32,
		dy: i32,
	},
	Button {
		button: MouseButton,
		down: bool,
	},
	/// Wheel in WHEEL_DELTA units (120 per notch); dx is horizontal. Signs follow Windows:
	/// positive dy scrolls up (wheel away from the user), positive dx scrolls right.
	Wheel {
		dx: i32,
		dy: i32,
	},
	/// Keyboard by scan code (set 1), as a WH_KEYBOARD_LL hook reports it.
	Key {
		scan: u16,
		extended: bool,
		down: bool,
	},
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MouseButton {
	Left,
	Right,
	Middle,
	Back,
	Forward,
}

impl MouseButton {
	/// One bit per button.
	pub(crate) fn bit(self) -> u8 {
		1 << self as u8
	}
}

/// The captured screen, in virtual-desktop pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScreenRect {
	pub x: i32,
	pub y: i32,
	pub width: i32,
	pub height: i32,
}

/// Bounds the held set against a misbehaving peer; no keyboard holds this many keys.
const MAX_HELD_KEYS: usize = 64;
const ALT: u16 = 0x38;
const TAB: u16 = 0x0F;
/// Left and right Shift, then Ctrl and Alt (either side).
const MODIFIERS: [u16; 4] = [0x2A, 0x36, 0x1D, ALT];
/// Enter and Space, which press what has the focus.
const PRESSES: [u16; 2] = [0x1C, 0x39];
/// The power and sleep keys some keyboards have, both extended.
const POWER_KEYS: [u16; 2] = [0x5E, 0x5F];

/// Where a press would land.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
	Open,
	/// One of this program's own windows: Leech never takes the controller's presses, so the
	/// controller cannot leave the call, end control or change what it may do.
	Own,
	/// A program running with more rights than this one (as administrator): Windows drops
	/// the input. It is still sent, in case Windows lets it through.
	Elevated,
	/// The Start menu's power button: only this PC's own hand turns it off.
	Power,
}

/// Where the pointer was put while the controller holds a button. Many games put it back each
/// time then, to turn the view, without hiding it: from there on they get the motion itself.
#[derive(Default)]
struct Drag {
	trail: VecDeque<(Instant, (i32, i32))>,
	/// Something put it back; stays until every button is up.
	pinned: bool,
	/// The window the button went down in.
	window: isize,
}
/// By then the pointer is where it was put, through the administrator helper too.
const ARRIVED: Duration = Duration::from_millis(12);
/// Programs that draw in a browser look at the mouse about 60 times a second, however fast the
/// screen is: measured, one left out every second point of a quick way, and once a tip that stayed
/// for 20 ms. A sharp corner stays for two looks. Tests do not wait.
const LOOKS: Duration = Duration::from_millis(if cfg!(test) { 0 } else { 34 });
/// So they miss what came shortly before the button went up. A line that was cut goes on from
/// before that.
const UNDRAWN: Duration = Duration::from_millis(34);
/// The host's cursor goes back this long after the controller's click or wheel, so a program
/// that asks where the cursor is on the click still finds it there.
const RESTORE_AFTER: Duration = Duration::from_millis(60);
/// Pixels it may be off.
const NEAR: i32 = 2;
/// The stand-in of the host's own pointer is up by then, so the cursor leaves its place unseen.
const HANDOVER: Duration = Duration::from_millis(20);
/// The controller keeps the cursor under their resting pointer this long: whatever opened under
/// it stays open.
const HOVERS: Duration = Duration::from_secs(30);
/// Windows hides the cursor for a moment while someone types; hidden longer, a game has it.
const GAME_AFTER: Duration = Duration::from_millis(250);

/// A stroke that waits longer than this after the controller finished it is forgotten: a click
/// that comes this late lands on something else.
const STALE: Duration = Duration::from_secs(15);
/// The most strokes that wait, and points of one.
const MAX_WAITING: usize = 64;
const MAX_POINTS: usize = 4096;
/// A pointer that moved no more pixels than this between down and up clicked.
pub(crate) const CLICK: i32 = 4;
/// The most places between two corners of a way.
const MAX_BETWEEN: usize = 256;
/// So many pixels beside the straight way is a bend, and not only the rounding to pixels.
const BEND: f64 = 0.4;

/// One press of the controller from down to up, made while this PC's own hand held a button.
/// Windows has one mouse and a program follows one drag at a time, so theirs waits here, shows
/// as a line on the screen, and is made whole as soon as this PC's own hand lets go.
struct Stroke {
	button: MouseButton,
	/// The corners of the way; what lies between two of them is straight.
	path: Vec<(i32, i32)>,
	/// Where the pointer went since the last corner before the end of `path`.
	since: Vec<(i32, i32)>,
	/// Points of `path` made so far.
	made: usize,
	/// When the controller let go.
	ended: Option<Instant>,
	/// The window it was meant for.
	window: isize,
	/// A drag with another button than the left, which turns the view in most programs. Made
	/// later it would turn it all by itself, so it begins where the pointer is by then.
	turns: bool,
	/// This PC's own hand cut it. It goes on only where the cursor still draws.
	cut: bool,
	/// Shift, Ctrl and Alt as the controller held them.
	modifiers: Vec<(u16, bool)>,
}
impl Stroke {
	fn new(button: MouseButton, at: (i32, i32), window: isize) -> Self {
		Self {
			button,
			path: vec![at],
			since: Vec::new(),
			made: 0,
			ended: None,
			window,
			turns: false,
			cut: false,
			modifiers: Vec::new(),
		}
	}

	fn to(&mut self, at: (i32, i32)) {
		if self.button != MouseButton::Left {
			let (x, y) = self.path[0];
			self.turns |= (at.0 - x).abs().max((at.1 - y).abs()) > CLICK;
			if self.turns {
				self.path[0] = at;
			}
			return;
		}
		let [.., corner, end] = self.path[..] else {
			if self.path[0] != at {
				self.path.push(at);
				self.since.push(at);
			}
			return;
		};
		if end == at {
			return;
		}
		// The end is no corner while everything since the last one lies on the way to `at`.
		if self.made < self.path.len()
			&& self.since.len() < MAX_BETWEEN
			&& self.since.iter().all(|&point| on_way(corner, at, point))
		{
			self.path.pop();
		} else {
			// Half way round a bend: without it a circle shows its corners.
			let middle = self
				.since
				.get(self.since.len().saturating_sub(1) / 2)
				.copied();
			if let Some(middle) = middle
				&& self.made < self.path.len()
				&& beside_way(corner, end, middle) > BEND
			{
				self.path.insert(self.path.len() - 1, middle);
			}
			self.since.clear();
		}
		if self.path.len() < MAX_POINTS {
			self.path.push(at);
			self.since.push(at);
		}
	}
}

/// Whether `point` is within a pixel of the straight way from `from` to `to`.
fn on_way(from: (i32, i32), to: (i32, i32), point: (i32, i32)) -> bool {
	beside_way(from, to, point) <= 1.0
}

/// How many pixels `point` is away from the straight way from `from` to `to`.
fn beside_way(from: (i32, i32), to: (i32, i32), point: (i32, i32)) -> f64 {
	let of = |(x, y): (i32, i32)| (f64::from(x - from.0), f64::from(y - from.1));
	let ((dx, dy), (x, y)) = (of(to), of(point));
	let share = ((x * dx + y * dy) / (dx * dx + dy * dy).max(1.0)).clamp(0.0, 1.0);
	(x - share * dx).hypot(y - share * dy)
}

/// With the administrator helper running, a program running as administrator takes input
/// like any other. Leech's own windows still refuse it.
fn route(target: Target, helper: bool) -> Target {
	match target {
		Target::Elevated if helper => Target::Open,
		target => target,
	}
}

/// Presses that did not reach their window since the last [`Injector::take_refused`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Refused {
	/// Clicks and keys meant for Leech itself, which ignores them.
	pub own: bool,
	/// Input for a program running as administrator, which Windows blocks.
	pub elevated: bool,
	/// A click on the power button, or a shutdown that was stopped.
	pub power: bool,
}

/// One injected event. A batch goes out as a single SendInput call.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
enum Out {
	/// Virtual-desktop pixel.
	Absolute {
		x: i32,
		y: i32,
	},
	Relative {
		dx: i32,
		dy: i32,
	},
	Button {
		button: MouseButton,
		down: bool,
	},
	Wheel {
		horizontal: bool,
		delta: i32,
	},
	Key {
		scan: u16,
		extended: bool,
		down: bool,
	},
}

/// Where events go; tests record them instead of injecting.
trait Output {
	fn send(&mut self, events: &[Out]);
	/// The host's cursor is hidden or captured, so moves go out relative.
	fn captured(&self) -> bool;
	/// The pixel the host's cursor is at.
	fn pointer(&self) -> Option<(i32, i32)>;
	/// Where a press goes: the window in front for keys (`None`), or the one under the
	/// pointer, at the pixel this injector last moved it to when it knows it.
	fn target(&mut self, pointer: Option<Option<(i32, i32)>>) -> Target;
	/// Enter would press the Start menu's power button.
	fn power_focused(&mut self) -> bool;
	/// This PC's own hand holds a mouse button.
	fn host_presses(&self) -> bool;
	/// It holds none, and no second click or wheel step of it is to be expected right now.
	fn host_done(&self) -> bool;
	/// This PC's own hand leaves its mouse alone.
	fn host_rests(&self) -> bool;
	/// This PC's own hand holds a button or moves its mouse, as far as anything sees it.
	fn host_plays(&self) -> bool;
	/// The cursor moved without the controller: this PC's own hand does not rest.
	fn host_moved(&mut self);
	/// The controller has the cursor from now on, to press or only to point; this PC's own
	/// pointer stays at `home`, in sight when `shown`. False when this PC's own hand just took
	/// it back.
	fn hold(&mut self, home: (i32, i32), press: bool, shown: bool) -> bool;
	/// Gives the cursor back: where this PC's own pointer went meanwhile, when known.
	fn release(&mut self) -> Option<(i32, i32)>;
	/// Points with the cursor; false when this PC's own hand has it.
	fn point(&mut self, at: (i32, i32)) -> bool;
	/// This PC's own hand took the cursor back since the last call, and lifted the
	/// controller's buttons.
	fn taken(&mut self) -> bool;
	/// The window at this pixel.
	fn window(&self, at: (i32, i32)) -> isize;
	/// The cursor has a picture of the program's own, as over the canvas of one that draws.
	fn draws(&self) -> bool;
	/// How long the screen shows one picture.
	fn frame(&self) -> Duration;
	/// The cursor makes a stroke that waited, so the controller's pointer is drawn beside it.
	/// Such a stroke may be cut for the wheel of this PC's own hand when it `yields`.
	fn beside(&mut self, yields: bool);
	/// Shows the ways of the strokes that wait.
	fn ink(&mut self, ways: Vec<Vec<(i32, i32)>>);
}

#[derive(Default)]
struct System {
	/// The administrator helper while it runs: everything goes out through it.
	helper: Option<Helper>,
}
impl Output for System {
	fn send(&mut self, events: &[Out]) {
		if events.is_empty() {
			return;
		}
		for event in events {
			if let Out::Button { button, down } = *event {
				crate::peer_cursor::peer_button(button.bit(), down);
			}
			if let Out::Button { down: true, .. } | Out::Key { down: true, .. } = *event {
				crate::power_guard::pressed(true);
			}
		}
		if let Some(helper) = &mut self.helper {
			if helper.send(events) {
				return;
			}
			// It is gone; Windows blocks administrator programs again.
			self.helper = None;
		}
		// Tests never inject real input, even through Drop.
		if !cfg!(test) {
			send(events);
		}
	}
	fn captured(&self) -> bool {
		cursor_hidden()
	}
	fn pointer(&self) -> Option<(i32, i32)> {
		cursor_place()
	}
	fn target(&mut self, pointer: Option<Option<(i32, i32)>>) -> Target {
		route(target(pointer), self.helper.is_some())
	}
	fn power_focused(&mut self) -> bool {
		start_focused()
	}
	fn host_presses(&self) -> bool {
		crate::peer_cursor::host_presses()
	}
	fn host_done(&self) -> bool {
		crate::peer_cursor::hand_done()
	}
	fn host_rests(&self) -> bool {
		crate::peer_cursor::hand_rests()
	}
	fn host_moved(&mut self) {
		crate::peer_cursor::hand_moved();
	}
	fn host_plays(&self) -> bool {
		crate::peer_cursor::hand_plays()
	}
	fn hold(&mut self, home: (i32, i32), press: bool, shown: bool) -> bool {
		crate::peer_cursor::hold(home, press, shown)
	}
	fn release(&mut self) -> Option<(i32, i32)> {
		Some(crate::peer_cursor::release())
	}
	fn point(&mut self, at: (i32, i32)) -> bool {
		// Tests never move the real cursor.
		cfg!(test) || crate::peer_cursor::point(at)
	}
	fn taken(&mut self) -> bool {
		crate::peer_cursor::taken()
	}
	fn window(&self, at: (i32, i32)) -> isize {
		window_at(at)
	}
	fn draws(&self) -> bool {
		crate::peer_cursor::cursor_draws()
	}
	fn frame(&self) -> Duration {
		crate::peer_cursor::frame()
	}
	fn beside(&mut self, yields: bool) {
		crate::peer_cursor::beside(yields);
	}
	fn ink(&mut self, ways: Vec<Vec<(i32, i32)>>) {
		crate::peer_cursor::ink(ways);
	}
}

pub struct Injector {
	screen: ScreenRect,
	keys: Vec<(u16, bool)>,
	buttons: Vec<MouseButton>,
	refused: Refused,
	/// The controller's own pointer, a virtual-desktop pixel. The cursor follows it while the
	/// host's own hand rests; otherwise it goes there only for presses, the wheel and drags.
	/// `None` in a game without a pointer.
	at: Option<(i32, i32)>,
	/// The host's cursor while the controller has it.
	lent: Option<Lent>,
	/// Buttons the host's own hand lifted while the controller held them: they count again once
	/// the controller let go.
	lifted: Vec<MouseButton>,
	/// Strokes made while this PC's own hand held a button, the oldest first. While there are
	/// any, every press of the controller goes through here and `buttons` holds only that of the
	/// first one, while it is being made.
	waiting: VecDeque<Stroke>,
	/// When the first one goes on, and how long each of its points stays.
	next: Instant,
	frame: Duration,
	/// The drag now is one over a canvas: cut short, it may go on from where it was.
	drawing: bool,
	/// Strokes that waited, and those forgotten, since [`Injector::take_waited`].
	waited: (u32, u32),
	/// The cursor is hidden or held in one place.
	hidden: Option<Hidden>,
	/// A game has the mouse while nobody holds a button, as a shooter does: it turns the view
	/// all the time and there is no pointer. Settled while no button is down.
	game: bool,
	drag: Drag,
	system: System,
}

#[derive(Clone, Copy)]
struct Hidden {
	/// Since when, or since a button was last down with it.
	since: Instant,
	/// A button was down meanwhile: a game turns the view with it, it is no moment of typing.
	held: bool,
}

/// What the controller's side has to know about the cursor here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Seen {
	/// The controller's mouse turns the view in a game, so their pointer holds still.
	pub locked: bool,
	/// It still shows then, held in one place.
	pub shown: bool,
	/// This PC's own pointer is out of sight.
	pub hidden: bool,
}

/// The host's cursor, at the controller's pointer.
#[derive(Clone, Copy)]
struct Lent {
	/// Where it was before.
	home: (i32, i32),
	/// Where it was put last, and when it is there for sure: input takes a moment. `None` when it
	/// is still at home or moved by motion.
	put: Option<((i32, i32), Instant)>,
	/// Since when, or when the controller last moved it.
	since: Instant,
	/// When it goes back, once the controller let go. `None` while they press or point.
	due: Option<Instant>,
}

impl Injector {
	pub fn new(screen: ScreenRect) -> Self {
		Self {
			screen,
			keys: Vec::new(),
			buttons: Vec::new(),
			refused: Refused::default(),
			at: None,
			lent: None,
			lifted: Vec::new(),
			waiting: VecDeque::new(),
			next: Instant::now(),
			frame: Duration::ZERO,
			drawing: false,
			waited: (0, 0),
			hidden: None,
			game: false,
			drag: Drag::default(),
			system: System::default(),
		}
	}

	/// From now on input goes out through the administrator helper, until it is gone.
	/// `None` lets it go.
	pub fn use_helper(&mut self, helper: Option<Helper>) {
		// What is held goes up the way it went down.
		self.release_all();
		self.system.helper = helper;
	}

	/// The host's pause and take-over keys, for the helper to catch where this PC's own
	/// keyboard hook sees nothing.
	pub fn watch_keys(&mut self, keys: [Option<(u16, bool)>; 2]) {
		if let Some(helper) = &mut self.system.helper
			&& !helper.watch(keys)
		{
			self.system.helper = None;
		}
	}

	pub fn helper_running(&self) -> bool {
		self.system.helper.is_some()
	}

	/// The captured screen changed: lets go of everything held and maps moves onto `screen`.
	pub fn set_screen(&mut self, screen: ScreenRect) {
		self.release_all();
		self.screen = screen;
		self.at = None;
	}

	/// Runs `act` with the real output.
	fn on_system(&mut self, act: impl FnOnce(&mut Self, &mut System)) {
		let mut system = std::mem::take(&mut self.system);
		act(self, &mut system);
		self.system = system;
	}

	/// What was refused since the last call.
	pub fn take_refused(&mut self) -> Refused {
		let mut refused = std::mem::take(&mut self.refused);
		refused.power |= crate::power_guard::take_refused();
		refused
	}

	/// Looks at the cursor when no input came, too.
	pub fn look(&mut self) -> Seen {
		self.on_system(|injector, out| injector.look_at(out));
		self.seen()
	}

	/// The cursor as of the last look.
	pub fn seen(&self) -> Seen {
		let hidden = self.hidden.is_some();
		let holds = !self.buttons.is_empty();
		let pinned = holds && self.drag.pinned;
		Seen {
			// While this PC's own hand turns the view with a button, the controller's pointer is
			// free: it is not their view.
			locked: if holds { hidden || pinned } else { self.game },
			shown: pinned && !hidden,
			hidden,
		}
	}

	/// Where to draw the controller's own pointer; nothing in a game without one.
	pub fn peer(&self) -> Option<(i32, i32)> {
		self.at
	}

	/// The host's cursor waits to go back after the controller's click or wheel, or their
	/// strokes wait for the host's own hand.
	pub fn restoring(&self) -> bool {
		!self.waiting.is_empty() || self.lent.is_some_and(|lent| lent.due.is_some())
	}

	/// How many strokes waited for the host's own hand since the last call, and how many of
	/// them were forgotten.
	pub fn take_waited(&mut self) -> (u32, u32) {
		std::mem::take(&mut self.waited)
	}

	/// Gives the host its cursor back once the controller is done with it.
	pub fn settle(&mut self) {
		self.on_system(|injector, out| injector.settle_to(out, false));
	}

	fn settle_to(&mut self, out: &mut impl Output, now: bool) {
		self.notice_taken(out);
		self.look_at(out);
		if !self.waiting.is_empty() {
			self.make(out);
		}
		// Their pointer came to rest while the cursor was still on its way there.
		if !now
			&& self.waiting.is_empty()
			&& self.hidden.is_none()
			&& self.buttons.is_empty()
			&& self.lent.is_some_and(|lent| lent.put.is_none())
			&& let Some(at) = self.at
		{
			self.hover(out, at);
		}
		if !self.buttons.is_empty() {
			return;
		}
		let Some(lent) = self.lent else {
			return;
		};
		// A game may still hide the cursor for a moment after the button went up. The host's own
		// pointer would stay where the controller's was.
		let late = self.hidden.is_some() && !self.game;
		if !now && (late || lent.due.is_none_or(|due| Instant::now() < due)) {
			return;
		}
		self.lent = None;
		// Where this PC's own hand moved its pointer meanwhile; a game that hides the cursor
		// now keeps it.
		let home = out.release().unwrap_or(lent.home);
		if !out.captured()
			&& let Some((x, y)) = out.pointer()
		{
			// What moved it unseen was this PC's own hand too.
			let (dx, dy) = lent.put.map_or((0, 0), |(put, _)| (x - put.0, y - put.1));
			out.send(&[Out::Absolute {
				x: home.0 + dx,
				y: home.1 + dy,
			}]);
		}
	}

	/// This PC's own hand took the cursor back: it is home, and what the controller held is up.
	fn notice_taken(&mut self, out: &mut impl Output) {
		if !out.taken() {
			return;
		}
		self.lent = None;
		let mut held = std::mem::take(&mut self.buttons);
		// A line over a canvas goes on where it was cut. Any other drag is over: what was dropped
		// there would be picked up again.
		let free = self.hidden.is_none() && !self.drag.pinned;
		let goes_on = free && self.drawing;
		if held.is_empty() {
			return;
		}
		if let Some(first) = self.waiting.front_mut() {
			if goes_on && first.made > 1 {
				first.cut = true;
				let undrawn = self.drag.trail.len().saturating_sub(1);
				let made = first.made.saturating_sub(undrawn).max(1);
				if out.window(first.path[made - 1]) == first.window {
					first.made = made;
				}
				held.clear();
			} else if free && first.made == 1 && (first.path.len() > 1 || first.cut) {
				// It did not get anywhere yet and begins again.
				held.clear();
			} else if self
				.waiting
				.pop_front()
				.is_some_and(|cut| cut.ended.is_some())
			{
				held.clear();
			}
		} else if goes_on
			&& let ([button], Some(at)) = (&held[..], self.at)
			&& out.window(at) == self.drag.window
		{
			let button = *button;
			let undrawn = std::mem::take(&mut self.drag.trail);
			let mut way = undrawn.into_iter().map(|(_, at)| at);
			let from = way.next().filter(|&from| {
				button == MouseButton::Left && out.window(from) == self.drag.window
			});
			self.wait(out, button, from.unwrap_or(at));
			if let Some(stroke) = self.waiting.front_mut() {
				stroke.cut = true;
				if from.is_some() {
					way.for_each(|at| stroke.to(at));
				}
			}
			held.clear();
		}
		self.lifted.append(&mut held);
		self.show(out);
	}

	/// The first stroke that waits cannot be made any more. A button still held counts again once
	/// the controller let go of it.
	fn drop_first(&mut self, out: &mut impl Output) {
		if let Some(stroke) = self.waiting.pop_front() {
			self.waited.1 += 1;
			if stroke.ended.is_none() {
				self.lifted.push(stroke.button);
			}
		}
		self.give_back(out);
		self.onward();
		self.show(out);
	}

	/// After a stroke that waited the cursor goes on to where the controller points by now.
	fn onward(&mut self) {
		if let Some(lent) = &mut self.lent
			&& lent.due.is_none()
		{
			lent.put = None;
		}
	}

	/// Lets go of every button for the controller.
	fn lift(&mut self, out: &mut impl Output) {
		let ups: Vec<Out> = self
			.buttons
			.drain(..)
			.map(|button| Out::Button {
				button,
				down: false,
			})
			.collect();
		out.send(&ups);
		self.give_back(out);
	}

	/// Shows what waits, from where it is made by now.
	fn show(&self, out: &mut impl Output) {
		out.ink(
			self.waiting
				.iter()
				.map(|stroke| stroke.path[stroke.made.saturating_sub(1)..].to_vec())
				.collect(),
		);
	}

	/// Nothing waits any more: a game took the mouse, or the controller may not use it.
	fn forget(&mut self, out: &mut impl Output) {
		if !self.waiting.is_empty() {
			self.waited.1 += self.waiting.len() as u32;
			self.waiting.clear();
			self.show(out);
		}
	}

	/// The controller holds `button`, as far as they know.
	fn holds(&self, button: MouseButton) -> bool {
		if self.waiting.is_empty() {
			self.buttons.contains(&button)
		} else {
			self.waiting
				.iter()
				.any(|stroke| stroke.button == button && stroke.ended.is_none())
		}
	}

	/// The controller let go of `button` in a stroke that waits.
	fn end_waiting(&mut self, out: &mut impl Output, button: MouseButton) {
		let before = self.waiting.len();
		self.waiting
			.retain(|stroke| !(stroke.button == button && stroke.turns && stroke.made == 0));
		if self.waiting.len() < before {
			self.waited.1 += 1;
			self.show(out);
		}
		for stroke in &mut self.waiting {
			if stroke.button == button {
				stroke.ended.get_or_insert_with(Instant::now);
			}
		}
	}

	/// Makes the next bit of the oldest stroke that waits, unless this PC's own hand is busy. A
	/// program that draws once per picture misses the corners between two of them, so each gets
	/// one.
	fn make(&mut self, out: &mut impl Output) {
		if self.pinned(out) || self.hidden.is_some() {
			// A game took the mouse. What the controller still holds turns its view from here on.
			let live = !self.buttons.is_empty()
				&& self.waiting.len() == 1
				&& self.waiting[0].ended.is_none();
			if live {
				self.waiting.clear();
				self.lend(out, true);
				self.show(out);
			} else {
				self.lift(out);
				self.forget(out);
			}
			return;
		}
		let now = Instant::now();
		let begins = self.buttons.is_empty();
		let busy = if begins {
			!out.host_done()
		} else {
			out.host_presses()
		};
		if busy || now < self.next {
			return;
		}
		let Some(stroke) = self.waiting.front_mut() else {
			return;
		};
		if begins {
			self.begin(out, now);
			return;
		}
		if let Some(&(x, y)) = stroke.path.get(stroke.made) {
			stroke.made += 1;
			if stroke.made == 2 {
				self.drawing = out.draws();
				out.beside(self.drawing);
			}
			// Left out, a point on a bend is not missed. The tip of a zigzag is, and so is the end
			// when the button goes up right after it.
			let bend = match stroke.path[stroke.made - 2..] {
				[before, at, after, ..] => beside_way(before, after, at) <= 1.5,
				_ => false,
			};
			if !bend {
				self.next = now + LOOKS.saturating_sub(self.frame);
			}
			self.drag.trail.push_back((now, (x, y)));
			self.sent_to((x, y));
			out.send(&[Out::Absolute { x, y }]);
		} else if stroke.ended.is_some() {
			self.waiting.pop_front();
			for stroke in &mut self.waiting {
				// The next ones waited for this one, not for this PC's own hand.
				stroke.ended = stroke.ended.map(|_| now);
			}
			self.lift(out);
			self.onward();
		} else {
			// Made as far as the controller is: from here on it is a drag like any other.
			self.waiting.pop_front();
			self.lend(out, true);
		}
		self.next = self.next.max(now) + self.frame;
		self.show(out);
	}

	/// Presses for the first stroke that waits. Things may have changed since it was admitted.
	fn begin(&mut self, out: &mut impl Output, now: Instant) {
		let Some(stroke) = self.waiting.front() else {
			return;
		};
		let (button, cut, window) = (stroke.button, stroke.cut, stroke.window);
		let from = stroke.path[stroke.made.saturating_sub(1)];
		let held = self.modifiers();
		let late = stroke.ended.is_some_and(|ended| ended.elapsed() >= STALE);
		let other = stroke.modifiers.iter().any(|key| !held.contains(key));
		let more = held.len() > stroke.modifiers.len();
		// The cursor is there already, on a loan that runs out.
		let landed = self.lent.is_some_and(|lent| {
			// The other buttons begin wherever the controller points by then.
			let there = |(at, _)| at == from || button != MouseButton::Left;
			lent.due.is_some() && lent.put.is_some_and(there)
		});
		if late
			|| other || out.window(from) != window
			|| !self.admits(out, Some(Some(from)))
			|| cut && landed && !out.draws()
		{
			self.drop_first(out);
			return;
		}
		// Shift or Ctrl is for what the controller does next.
		if more {
			return;
		}
		let mut events = Vec::with_capacity(2);
		if !self.borrow(out, from, &mut events) {
			return;
		}
		self.frame = out.frame();
		out.beside(cut);
		if cut && !landed {
			// Until the program under it showed its cursor. It goes home by itself when the
			// stroke does not begin then, for whatever reason.
			out.send(&events);
			self.next = now + self.frame * 4;
			if let Some(lent) = &mut self.lent {
				lent.due = Some(self.next + RESTORE_AFTER);
			}
			return;
		}
		self.drawing = cut;
		if let Some(stroke) = self.waiting.front_mut() {
			stroke.made = stroke.made.max(1);
		}
		self.drag = Drag {
			trail: VecDeque::from([(now, from)]),
			pinned: false,
			window,
		};
		self.buttons.push(button);
		events.push(Out::Button { button, down: true });
		out.send(&events);
		self.next = now + self.frame;
		self.show(out);
	}

	/// Shift, Ctrl and Alt the controller holds.
	fn modifiers(&self) -> Vec<(u16, bool)> {
		let mut held = self.keys.clone();
		held.retain(|(scan, _)| MODIFIERS.contains(scan));
		held
	}

	/// The controller gets the cursor, or keeps it, to press or only to point; false when this
	/// PC's own hand has it.
	fn lend(&mut self, out: &mut impl Output, press: bool) -> bool {
		if self.lent.is_none() {
			self.lent = out.pointer().map(|home| Lent {
				home,
				put: None,
				since: Instant::now(),
				due: None,
			});
		}
		// Without a place to go back to (the lock screen) nothing is kept apart.
		let Some(lent) = &mut self.lent else {
			return true;
		};
		lent.due = None;
		let theirs = out.hold(lent.home, press, !self.game);
		if !theirs {
			self.lent = None;
		}
		theirs
	}

	/// Takes the cursor to `at` for a press or wheel of the controller; false when this PC's
	/// own hand has it.
	fn borrow(&mut self, out: &mut impl Output, at: (i32, i32), events: &mut Vec<Out>) -> bool {
		if !self.lend(out, true) {
			return false;
		}
		self.sent_to(at);
		events.push(Out::Absolute { x: at.0, y: at.1 });
		true
	}

	/// The cursor goes to `at` through the input queue.
	fn sent_to(&mut self, at: (i32, i32)) {
		if let Some(lent) = &mut self.lent {
			lent.put = Some((at, Instant::now() + ARRIVED));
		}
	}

	/// After the controller's last button or wheel: they keep pointing with the cursor while the
	/// host's own hand rests, or it goes home soon.
	fn give_back(&mut self, out: &mut impl Output) {
		if !self.buttons.is_empty() {
			return;
		}
		if let Some(lent) = &mut self.lent {
			if self.game {
				lent.due = Some(Instant::now());
			} else if out.host_rests() && !out.captured() && out.hold(lent.home, false, true) {
				lent.since = Instant::now();
				lent.due = None;
			} else {
				lent.due = Some(Instant::now() + RESTORE_AFTER);
			}
		}
	}

	/// Points at `at` with the cursor itself while the host's own hand rests, so what is under it
	/// answers as it does to a mouse.
	fn hover(&mut self, out: &mut impl Output, at: (i32, i32)) {
		if self.lent.is_none() && !(out.host_rests() && self.lend(out, false)) {
			return;
		}
		let Some(lent) = &mut self.lent else {
			return;
		};
		if lent.due.is_some() || lent.put.is_none() && lent.since.elapsed() < HANDOVER {
			return;
		}
		// Something else moved it: the host's own hand, where the hook does not see it.
		let strayed = lent.put.is_some_and(|((x, y), sure)| {
			sure <= Instant::now()
				&& out
					.pointer()
					.is_some_and(|(a, b)| (a - x).abs() > NEAR || (b - y).abs() > NEAR)
		});
		if strayed {
			out.host_moved();
			self.settle_to(out, true);
		} else if out.point(at) {
			lent.put = Some((at, Instant::now()));
			lent.since = Instant::now();
		} else {
			self.lent = None;
		}
	}

	/// Notes whether the cursor is hidden and whether a game has the mouse for good. One that
	/// hides the cursor only while a button is down gives it back afterwards.
	fn look_at(&mut self, out: &impl Output) {
		let held = !self.buttons.is_empty() || out.host_presses();
		if !out.captured() {
			self.hidden = None;
			self.game &= held;
			return;
		}
		let now = Instant::now();
		let hidden = self.hidden.get_or_insert(Hidden {
			since: now,
			held: false,
		});
		if held {
			(hidden.since, hidden.held) = (now, true);
		} else {
			self.game |= hidden.since.elapsed() >= GAME_AFTER;
		}
	}

	/// Whoever holds a button has the mouse until they let go, and a game that always has it
	/// belongs to the host's own hand while that is in use.
	fn host_first(&self, out: &impl Output) -> bool {
		self.buttons.is_empty() && (out.host_presses() || self.game && out.host_plays())
	}

	/// Looks whether a program put the pointer back since the drag last moved it.
	fn pinned(&mut self, out: &impl Output) -> bool {
		if self.buttons.is_empty() {
			self.drag = Drag::default();
		}
		let Drag { trail, pinned, .. } = &mut self.drag;
		if !*pinned && let Some(last) = trail.iter().rposition(|(at, _)| at.elapsed() >= ARRIVED) {
			*pinned = out.pointer().is_some_and(|(x, y)| {
				!trail
					.iter()
					.skip(last)
					.any(|(_, (a, b))| (a - x).abs() <= NEAR && (b - y).abs() <= NEAR)
			});
			let drawn = trail.iter().rposition(|(at, _)| at.elapsed() >= UNDRAWN);
			trail.drain(..drawn.unwrap_or(0));
		}
		*pinned
	}

	/// Whether a new press may go to its window, the one in front for keys (`None`); notes the
	/// ones that do not get there.
	fn admits(&mut self, out: &mut impl Output, pointer: Option<Option<(i32, i32)>>) -> bool {
		match out.target(pointer) {
			Target::Open => true,
			Target::Own => {
				self.refused.own = true;
				false
			}
			Target::Elevated => {
				self.refused.elevated = true;
				true
			}
			Target::Power => {
				self.refused.power = true;
				false
			}
		}
	}

	/// Whether a new key press may go to the window in front. Shift, Ctrl and Alt do nothing
	/// alone and Alt+Tab goes to Windows, so they pass even into Leech: the controller can
	/// still switch away from it.
	fn admits_key(&mut self, out: &mut impl Output, (scan, extended): (u16, bool)) -> bool {
		if extended && POWER_KEYS.contains(&scan) || PRESSES.contains(&scan) && out.power_focused()
		{
			self.refused.power = true;
			return false;
		}
		MODIFIERS.contains(&scan)
			|| (scan == TAB && self.keys.iter().any(|&(held, _)| held == ALT))
			|| self.admits(out, None)
	}

	/// Presses `button` for the controller at their pointer. While this PC's own hand has the
	/// mouse the press waits: as a [`Stroke`] where there is a pointer, and in a game until the
	/// viewer's held snapshots bring it again after that hand let go.
	fn press_to(&mut self, out: &mut impl Output, button: MouseButton) {
		self.look_at(out);
		if self.holds(button) || self.lifted.contains(&button) {
			return;
		}
		let first = self.host_first(out);
		let place = self.at.filter(|_| self.hidden.is_none());
		let waits = first || !self.waiting.is_empty();
		if place.is_none() && waits || !self.admits(out, Some(self.at)) {
			return;
		}
		if let Some(at) = place
			&& (waits || button == MouseButton::Left && self.buttons.is_empty() && !out.host_done())
		{
			self.wait(out, button, at);
			return;
		}
		let mut events = Vec::with_capacity(2);
		if self.buttons.is_empty() {
			self.drag = Drag::default();
			// From here on this PC's own motion moves only its own pointer, in a game too.
			let theirs = match self.at {
				Some(at) if !self.game => self.borrow(out, at, &mut events),
				None if !self.game => true,
				_ => self.lend(out, true),
			};
			if !theirs {
				// This PC's own hand was a moment faster.
				if let Some(at) = place {
					self.notice_taken(out);
					self.wait(out, button, at);
				}
				return;
			}
			self.drawing = false;
			if let Some(at) = self.at {
				self.drag.trail.push_back((Instant::now(), at));
				self.drag.window = out.window(at);
			}
		}
		self.buttons.push(button);
		events.push(Out::Button { button, down: true });
		out.send(&events);
	}

	/// The controller's press waits for this PC's own hand.
	/// One button at a time: a second one comes again with the viewer's snapshots.
	fn wait(&mut self, out: &mut impl Output, button: MouseButton, at: (i32, i32)) {
		let busy = |stroke: &Stroke| stroke.ended.is_none();
		if self.waiting.len() < MAX_WAITING && !self.waiting.back().is_some_and(busy) {
			self.waited.0 += 1;
			let mut stroke = Stroke::new(button, at, out.window(at));
			stroke.modifiers = self.modifiers();
			self.waiting.push_back(stroke);
			self.show(out);
		}
	}

	/// Applies one input when allowed; tracks what is held.
	pub fn apply(&mut self, input: Input, keyboard: bool, mouse: bool) {
		self.on_system(|injector, out| injector.apply_to(out, input, keyboard, mouse));
	}

	/// Releases every key and button this injector holds (pause, permission change, end).
	pub fn release_all(&mut self) {
		self.on_system(|injector, out| injector.release_all_to(out));
	}

	/// Brings held state in line with the viewer's snapshot (lost packets never leave a key down).
	pub fn sync_held(
		&mut self,
		keys: &[(u16, bool)],
		buttons: &[MouseButton],
		keyboard: bool,
		mouse: bool,
	) {
		self.on_system(|injector, out| injector.sync_held_to(out, keys, buttons, keyboard, mouse));
	}

	fn apply_to(&mut self, out: &mut impl Output, input: Input, keyboard: bool, mouse: bool) {
		self.notice_taken(out);
		match input {
			Input::Move { x, y, dx, dy } if mouse => {
				let at = (
					pixel(x, self.screen.x, self.screen.width),
					pixel(y, self.screen.y, self.screen.height),
				);
				let motion = Out::Relative { dx, dy };
				let moves = dx != 0 || dy != 0;
				self.look_at(out);
				if !self.waiting.is_empty() && self.hidden.is_none() {
					self.at = Some(at);
					if let Some(stroke) = self.waiting.back_mut()
						&& stroke.ended.is_none()
					{
						stroke.to(at);
						self.show(out);
					}
				} else if !self.buttons.is_empty() {
					if self.hidden.is_some() || self.pinned(out) {
						// The view turns with it, and the pointer stays where the button went down.
						self.drag.trail.clear();
						if moves {
							out.send(&[motion]);
						}
						return;
					}
					if self.drag.trail.len() == 1 {
						self.drawing = out.draws();
					}
					self.at = Some(at);
					self.drag.trail.push_back((Instant::now(), at));
					self.sent_to(at);
					out.send(&[Out::Absolute { x: at.0, y: at.1 }]);
				} else if self.game {
					self.settle_to(out, true);
					self.at = None;
					if moves && !self.host_first(out) {
						out.send(&[motion]);
					}
				} else if let Some(hidden) = self.hidden {
					self.at = Some(at);
					if hidden.held {
						// This PC's own hand turns a view with a button, or someone just did.
						return;
					}
					// Hidden only just now, as while typing: any motion brings it back.
					if self.lent.is_none() && out.host_rests() {
						self.lend(out, false);
					}
					if let Some(lent) = &mut self.lent {
						lent.put = None;
						if moves {
							out.send(&[motion]);
						}
					}
				} else {
					self.at = Some(at);
					self.hover(out, at);
				}
			}
			Input::Wheel { dx, dy } if mouse => {
				self.look_at(out);
				if self.host_first(out)
					|| !self.waiting.is_empty()
					|| !self.admits(out, Some(self.at))
				{
					return;
				}
				let mut events = Vec::with_capacity(3);
				// Windows scrolls what is under the cursor.
				let place = self.at.filter(|_| self.buttons.is_empty() && !self.game);
				if let Some(at) = place
					&& !self.borrow(out, at, &mut events)
				{
					return;
				}
				if dy != 0 {
					events.push(Out::Wheel {
						horizontal: false,
						delta: dy,
					});
				}
				if dx != 0 {
					events.push(Out::Wheel {
						horizontal: true,
						delta: dx,
					});
				}
				out.send(&events);
				if place.is_some() {
					self.give_back(out);
				}
			}
			// Releasing what is held is always allowed; pressing needs the permission.
			Input::Button { button, down: true } => {
				self.lifted.retain(|lifted| *lifted != button);
				if mouse {
					self.press_to(out, button);
				}
			}
			Input::Button {
				button,
				down: false,
			} => {
				self.lifted.retain(|lifted| *lifted != button);
				if !self.waiting.is_empty() {
					self.end_waiting(out, button);
				} else if self.buttons.contains(&button) {
					// A game that hid the cursor for the button has from now on to show it.
					self.look_at(out);
					self.buttons.retain(|held| *held != button);
					out.send(&[Out::Button {
						button,
						down: false,
					}]);
					self.give_back(out);
				}
			}
			Input::Key {
				scan,
				extended,
				down,
			} => {
				let key = (scan, extended);
				let held = self.keys.contains(&key);
				if down {
					// A down for a held key is auto-repeat and passes through.
					if !keyboard
						|| scan == 0 || (!held
						&& (self.keys.len() >= MAX_HELD_KEYS || !self.admits_key(out, key)))
					{
						return;
					}
					if !held {
						self.keys.push(key);
					}
				} else if held {
					self.keys.retain(|held| *held != key);
				} else {
					return;
				}
				out.send(&[Out::Key {
					scan,
					extended,
					down,
				}]);
			}
			// Without the mouse there is no pointer of theirs to show.
			Input::Move { .. } => self.at = None,
			Input::Wheel { .. } => {}
		}
	}

	fn release_all_to(&mut self, out: &mut impl Output) {
		self.notice_taken(out);
		self.forget(out);
		let keys = self.keys.drain(..).map(|(scan, extended)| Out::Key {
			scan,
			extended,
			down: false,
		});
		let buttons = self.buttons.drain(..).map(|button| Out::Button {
			button,
			down: false,
		});
		out.send(&keys.chain(buttons).collect::<Vec<_>>());
		self.lifted.clear();
		self.settle_to(out, true);
		self.at = None;
	}

	/// Releases held entries missing from the snapshot (and all of a kind that is not allowed),
	/// then presses snapshot entries not held yet.
	fn sync_held_to(
		&mut self,
		out: &mut impl Output,
		keys: &[(u16, bool)],
		buttons: &[MouseButton],
		keyboard: bool,
		mouse: bool,
	) {
		self.notice_taken(out);
		self.lifted.retain(|lifted| buttons.contains(lifted));
		let waits = !self.waiting.is_empty();
		if waits {
			for button in self
				.waiting
				.iter()
				.map(|stroke| stroke.button)
				.collect::<Vec<_>>()
			{
				if !(mouse && buttons.contains(&button)) {
					self.end_waiting(out, button);
				}
			}
		}
		let holding = !waits && !self.buttons.is_empty();
		if holding {
			self.look_at(out);
		}
		let mut events = Vec::new();
		self.keys.retain(|&(scan, extended)| {
			let keep = keyboard && keys.contains(&(scan, extended));
			if !keep {
				events.push(Out::Key {
					scan,
					extended,
					down: false,
				});
			}
			keep
		});
		self.buttons.retain(|&button| {
			let keep = waits || mouse && buttons.contains(&button);
			if !keep {
				events.push(Out::Button {
					button,
					down: false,
				});
			}
			keep
		});
		if keyboard {
			for &(scan, extended) in keys {
				if scan != 0
					&& self.keys.len() < MAX_HELD_KEYS
					&& !self.keys.contains(&(scan, extended))
					&& self.admits_key(out, (scan, extended))
				{
					self.keys.push((scan, extended));
					events.push(Out::Key {
						scan,
						extended,
						down: true,
					});
				}
			}
		}
		out.send(&events);
		if mouse {
			for &button in buttons {
				self.press_to(out, button);
			}
		}
		if holding {
			self.give_back(out);
		} else if self.waiting.is_empty()
			&& self.lent.is_some_and(|lent| lent.since.elapsed() >= HOVERS)
		{
			self.settle_to(out, true);
		}
	}
}

impl Drop for Injector {
	fn drop(&mut self) {
		self.release_all();
	}
}

/// The pixel at `fraction` (0..=1) along a span of the screen; out-of-range and NaN clamp.
fn pixel(fraction: f32, start: i32, size: i32) -> i32 {
	let size = size.max(1);
	// `as` saturates and maps NaN to 0.
	let offset = (f64::from(fraction) * f64::from(size)).floor() as i32;
	start.saturating_add(offset.clamp(0, size - 1))
}

/// SendInput maps a normalized coordinate n to pixel origin + floor(n * size / 65536) (as
/// observed, not documented), so the smallest n that lands on `pixel` is
/// ceil((pixel - origin) * 65536 / size). That stays under half a pixel past it for any size
/// below 32768, so a rounding mapping lands there too.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn normalize(pixel: i32, origin: i32, size: i32) -> i32 {
	let size = i64::from(size.max(1));
	let offset = (i64::from(pixel) - i64::from(origin)).clamp(0, size - 1);
	((offset * 65536 + size - 1) / size).min(65535) as i32
}

#[cfg(target_os = "windows")]
pub use windows_input::cursor_hidden;
#[cfg(target_os = "windows")]
pub(crate) use windows_input::cursor_place;
#[cfg(target_os = "windows")]
use windows_input::{send, start_focused, target, window_at};

#[cfg(target_os = "windows")]
mod windows_input {
	use super::{MouseButton, Out, Target, normalize};
	use crate::power_guard::{power_button, power_focused};
	use windows::Win32::Foundation::{CloseHandle, HANDLE, POINT, RECT};
	use windows::Win32::Security::{
		GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL,
		TOKEN_QUERY, TokenIntegrityLevel,
	};
	use windows::Win32::System::Threading::{
		GetCurrentProcess, GetCurrentProcessId, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
		PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
	};
	use windows::Win32::UI::Input::KeyboardAndMouse::{
		INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
		KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE,
		MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
		MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
		MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
		SendInput, VIRTUAL_KEY,
	};
	use windows::Win32::UI::WindowsAndMessaging::{
		CURSOR_SHOWING, CURSOR_SUPPRESSED, CURSORINFO, GA_ROOT, GetAncestor, GetClipCursor,
		GetCursorInfo, GetCursorPos, GetForegroundWindow, GetSystemMetrics,
		GetWindowThreadProcessId, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_SWAPBUTTON,
		SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WindowFromPoint, XBUTTON1, XBUTTON2,
	};
	use windows::core::PWSTR;

	/// A cursor clipped into a square this small (px) is captured by a game.
	const CAPTURE_CLIP: i32 = 32;

	/// The virtual desktop at send time, and whether the user swapped the mouse buttons.
	#[derive(Clone, Copy)]
	pub(super) struct Desk {
		pub x: i32,
		pub y: i32,
		pub width: i32,
		pub height: i32,
		pub swapped: bool,
	}

	/// The virtual desktop now.
	pub(super) fn desk() -> Desk {
		// SAFETY: GetSystemMetrics only reads system values.
		unsafe {
			Desk {
				x: GetSystemMetrics(SM_XVIRTUALSCREEN),
				y: GetSystemMetrics(SM_YVIRTUALSCREEN),
				width: GetSystemMetrics(SM_CXVIRTUALSCREEN),
				height: GetSystemMetrics(SM_CYVIRTUALSCREEN),
				swapped: GetSystemMetrics(SM_SWAPBUTTON) != 0,
			}
		}
	}

	pub(super) fn send(events: &[Out]) {
		let desk = desk();
		let inputs: Vec<INPUT> = events.iter().map(|event| to_input(*event, desk)).collect();
		// SAFETY: initialized INPUTs whose union member matches their type, with the
		// documented element size. UIPI or the secure desktop may still drop them silently.
		unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
	}

	pub(super) fn to_input(event: Out, desk: Desk) -> INPUT {
		let mouse = |dx: i32, dy: i32, data: i32, flags: MOUSE_EVENT_FLAGS| INPUT {
			r#type: INPUT_MOUSE,
			Anonymous: INPUT_0 {
				mi: MOUSEINPUT {
					dx,
					dy,
					// Signed wheel deltas travel in this DWORD as two's complement.
					mouseData: data as u32,
					dwFlags: flags,
					time: 0,
					dwExtraInfo: super::INJECTED_MARK,
				},
			},
		};
		match event {
			Out::Absolute { x, y } => mouse(
				normalize(x, desk.x, desk.width),
				normalize(y, desk.y, desk.height),
				0,
				MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
			),
			Out::Relative { dx, dy } => mouse(dx, dy, 0, MOUSEEVENTF_MOVE),
			Out::Wheel { horizontal, delta } => mouse(
				0,
				0,
				delta,
				if horizontal {
					MOUSEEVENTF_HWHEEL
				} else {
					MOUSEEVENTF_WHEEL
				},
			),
			Out::Button { button, down } => {
				// SendInput presses physical buttons; the viewer means primary/secondary.
				let button = match (button, desk.swapped) {
					(MouseButton::Left, true) => MouseButton::Right,
					(MouseButton::Right, true) => MouseButton::Left,
					(button, _) => button,
				};
				let (flags, data) = match (button, down) {
					(MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
					(MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
					(MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
					(MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
					(MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
					(MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
					(MouseButton::Back, true) => (MOUSEEVENTF_XDOWN, XBUTTON1),
					(MouseButton::Back, false) => (MOUSEEVENTF_XUP, XBUTTON1),
					(MouseButton::Forward, true) => (MOUSEEVENTF_XDOWN, XBUTTON2),
					(MouseButton::Forward, false) => (MOUSEEVENTF_XUP, XBUTTON2),
				};
				mouse(0, 0, i32::from(data), flags)
			}
			Out::Key {
				scan,
				extended,
				down,
			} => {
				// By scan code, so games reading raw input or DirectInput see the key.
				let mut flags = KEYEVENTF_SCANCODE;
				if extended {
					flags |= KEYEVENTF_EXTENDEDKEY;
				}
				if !down {
					flags |= KEYEVENTF_KEYUP;
				}
				INPUT {
					r#type: INPUT_KEYBOARD,
					Anonymous: INPUT_0 {
						ki: KEYBDINPUT {
							wVk: VIRTUAL_KEY(0),
							wScan: scan,
							dwFlags: flags,
							time: 0,
							dwExtraInfo: super::INJECTED_MARK,
						},
					},
				}
			}
		}
	}

	/// The window a press reaches: the one in front for keys, or the one under the pointer.
	/// The top-level window at this pixel.
	pub(super) fn window_at((x, y): (i32, i32)) -> isize {
		// SAFETY: plain window queries.
		unsafe { GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOT) }.0 as isize
	}

	pub(super) fn target(pointer: Option<Option<(i32, i32)>>) -> Target {
		// SAFETY: plain window queries; a window that is gone gives a null handle or pid 0.
		let window = unsafe {
			match pointer {
				None => GetForegroundWindow(),
				Some(Some((x, y))) => WindowFromPoint(POINT { x, y }),
				Some(None) => {
					let mut at = POINT::default();
					if GetCursorPos(&mut at).is_err() {
						return Target::Open;
					}
					WindowFromPoint(at)
				}
			}
		};
		if window.is_invalid() {
			return Target::Open;
		}
		let mut process = 0;
		// SAFETY: as above.
		unsafe { GetWindowThreadProcessId(window, Some(&mut process)) };
		if process == 0 {
			return Target::Open;
		}
		// SAFETY: reads this process's id.
		if process == unsafe { GetCurrentProcessId() } {
			return Target::Own;
		}
		thread_local! {
			/// The last process asked about, whether it outranks this one and whether it is the
			/// Start menu.
			static LAST: std::cell::Cell<(u32, bool, bool)> =
				const { std::cell::Cell::new((0, false, false)) };
		}
		let (known, elevated, start) = LAST.get();
		let (elevated, start) = if known == process {
			(elevated, start)
		} else {
			// A process whose rights cannot even be read runs above this one.
			let elevated = integrity(Some(process))
				.is_none_or(|theirs| integrity(None).is_some_and(|ours| theirs > ours));
			let start = is_start(process);
			LAST.set((process, elevated, start));
			(elevated, start)
		};
		if start && pointer.is_some_and(|at| at.or_else(cursor_place).is_some_and(power_button)) {
			return Target::Power;
		}
		if elevated {
			Target::Elevated
		} else {
			Target::Open
		}
	}

	/// Whether Enter would press the Start menu's power button.
	pub(super) fn start_focused() -> bool {
		let mut process = 0;
		// SAFETY: plain window queries; writes the one number it is given.
		unsafe { GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut process)) };
		is_start(process) && power_focused()
	}

	/// Whether this process shows the Start menu.
	fn is_start(process: u32) -> bool {
		let mut path = [0_u16; 512];
		let mut length = path.len() as u32;
		// SAFETY: the handle opened here is closed here; the path is written into a buffer of the
		// length given.
		let named = unsafe {
			let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process) else {
				return false;
			};
			let named = QueryFullProcessImageNameW(
				handle,
				PROCESS_NAME_WIN32,
				PWSTR(path.as_mut_ptr()),
				&mut length,
			);
			let _ = CloseHandle(handle);
			named.is_ok()
		};
		named
			&& String::from_utf16_lossy(&path[..length as usize])
				.rsplit('\\')
				.next()
				.is_some_and(|name| {
					["StartMenuExperienceHost.exe", "ShellExperienceHost.exe"]
						.iter()
						.any(|start| name.eq_ignore_ascii_case(start))
				})
	}

	#[cfg(test)]
	pub(super) fn integrity_of_self() -> Option<u32> {
		integrity(None)
	}

	/// The mandatory integrity level (UIPI's rank) of a process, or of this one.
	pub(super) fn integrity(process: Option<u32>) -> Option<u32> {
		// SAFETY: every handle opened here is closed here; the label is read from a buffer
		// aligned for it that GetTokenInformation filled, and its SID points inside it.
		unsafe {
			let handle = match process {
				Some(id) => OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, id).ok()?,
				None => GetCurrentProcess(),
			};
			let mut token = HANDLE::default();
			let opened = OpenProcessToken(handle, TOKEN_QUERY, &mut token);
			if process.is_some() {
				let _ = CloseHandle(handle);
			}
			opened.ok()?;
			let mut buffer = [0_u64; 16];
			let mut length = 0;
			let read = GetTokenInformation(
				token,
				TokenIntegrityLevel,
				Some(buffer.as_mut_ptr().cast()),
				size_of_val(&buffer) as u32,
				&mut length,
			);
			let _ = CloseHandle(token);
			read.ok()?;
			let label = &*buffer.as_ptr().cast::<TOKEN_MANDATORY_LABEL>();
			let count = *GetSidSubAuthorityCount(label.Label.Sid);
			Some(*GetSidSubAuthority(
				label.Label.Sid,
				u32::from(count).checked_sub(1)?,
			))
		}
	}

	pub(crate) fn cursor_place() -> Option<(i32, i32)> {
		let mut at = POINT::default();
		// SAFETY: writes the one point it is given; fails on the secure desktop.
		unsafe { GetCursorPos(&mut at) }.ok()?;
		Some((at.x, at.y))
	}

	/// True while the host's cursor is hidden (a game captured the mouse): the viewer then
	/// sends relative motion and locks its own pointer.
	pub fn cursor_hidden() -> bool {
		let mut info = CURSORINFO {
			cbSize: size_of::<CURSORINFO>() as u32,
			..Default::default()
		};
		let mut clip = RECT::default();
		// SAFETY: stack structs; cbSize is set as GetCursorInfo requires. Both fail on the
		// secure desktop, which then counts as not hidden.
		let (cursor, clipped) = unsafe { (GetCursorInfo(&mut info), GetClipCursor(&mut clip)) };
		if cursor.is_err() {
			return false;
		}
		// Games hide the cursor with ShowCursor (flags) or SetCursor(NULL) (no handle).
		info.flags.0 & CURSOR_SHOWING.0 == 0
			|| info.flags.0 & CURSOR_SUPPRESSED.0 != 0
			|| info.hCursor.is_invalid()
			|| (clipped.is_ok()
				&& clip.right - clip.left <= CAPTURE_CLIP
				&& clip.bottom - clip.top <= CAPTURE_CLIP)
	}
}

#[cfg(not(target_os = "windows"))]
fn send(_events: &[Out]) {}

#[cfg(not(target_os = "windows"))]
fn start_focused() -> bool {
	false
}

#[cfg(not(target_os = "windows"))]
fn window_at(_at: (i32, i32)) -> isize {
	0
}

#[cfg(not(target_os = "windows"))]
fn target(_pointer: Option<Option<(i32, i32)>>) -> Target {
	Target::Open
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn cursor_place() -> Option<(i32, i32)> {
	None
}

/// True while the host's cursor is hidden (a game captured the mouse): the viewer then sends
/// relative motion and locks its own pointer.
#[cfg(not(target_os = "windows"))]
pub fn cursor_hidden() -> bool {
	false
}

#[cfg(test)]
mod tests {
	use super::*;

	struct Recorder {
		sent: Vec<Out>,
		captured: bool,
		pointer: Option<(i32, i32)>,
		target: Target,
		/// This PC's own hand holds a button.
		presses: bool,
		/// This PC's own hand moved its mouse lately.
		moving: bool,
		/// Where this PC's own pointer waits while the controller has the cursor, and whether
		/// they press with it.
		held: Option<((i32, i32), bool)>,
		/// It shows there.
		shown: bool,
		/// How far this PC's own hand moved it meanwhile.
		wandered: (i32, i32),
		/// This PC's own hand took the cursor back.
		took: bool,
		/// Where the controller pointed with the cursor.
		pointed: Vec<(i32, i32)>,
		/// The power button has the focus.
		power: bool,
		window: isize,
		/// A place in another window.
		beside: Option<(i32, i32)>,
		draws: bool,
		ink: Vec<Vec<(i32, i32)>>,
		/// What Windows has down for the controller.
		down: Vec<MouseButton>,
		/// A game puts the pointer back all the time.
		pins: bool,
		/// This PC's own hand may click again.
		busy: bool,
	}
	impl Default for Recorder {
		fn default() -> Self {
			Self {
				sent: Vec::new(),
				captured: false,
				pointer: None,
				target: Target::Open,
				presses: false,
				moving: false,
				held: None,
				shown: false,
				wandered: (0, 0),
				took: false,
				pointed: Vec::new(),
				power: false,
				window: 1,
				beside: None,
				draws: false,
				ink: Vec::new(),
				down: Vec::new(),
				pins: false,
				busy: false,
			}
		}
	}
	impl Output for Recorder {
		fn send(&mut self, events: &[Out]) {
			self.sent.extend_from_slice(events);
			for event in events {
				match *event {
					Out::Absolute { x, y } if !self.pins => {
						self.pointer = self.pointer.map(|_| (x, y));
					}
					Out::Button { button, down } => {
						assert_ne!(self.down.contains(&button), down, "{button:?} twice");
						self.down.retain(|held| *held != button);
						self.down.extend(down.then_some(button));
					}
					_ => {}
				}
			}
		}
		fn captured(&self) -> bool {
			self.captured
		}
		fn pointer(&self) -> Option<(i32, i32)> {
			self.pointer
		}
		fn target(&mut self, _pointer: Option<Option<(i32, i32)>>) -> Target {
			self.target
		}
		fn power_focused(&mut self) -> bool {
			self.power
		}
		fn host_presses(&self) -> bool {
			self.presses
		}
		fn host_done(&self) -> bool {
			!self.presses && !self.busy
		}
		fn host_rests(&self) -> bool {
			!self.presses && !self.moving
		}
		fn host_moved(&mut self) {
			self.moving = true;
		}
		fn host_plays(&self) -> bool {
			self.presses || self.moving
		}
		fn hold(&mut self, home: (i32, i32), press: bool, shown: bool) -> bool {
			self.shown = shown;
			let home = self.held.map_or(home, |(home, _)| home);
			self.held = (!self.took).then_some((home, press));
			!self.took
		}
		fn release(&mut self) -> Option<(i32, i32)> {
			let ((x, y), _) = self.held.take()?;
			Some((x + self.wandered.0, y + self.wandered.1))
		}
		fn point(&mut self, at: (i32, i32)) -> bool {
			if self.held.is_some() {
				self.pointed.push(at);
				self.pointer = Some(at);
			}
			self.held.is_some()
		}
		fn taken(&mut self) -> bool {
			std::mem::take(&mut self.took)
		}
		fn window(&self, at: (i32, i32)) -> isize {
			self.window + isize::from(self.beside == Some(at))
		}
		fn draws(&self) -> bool {
			self.draws
		}
		fn frame(&self) -> Duration {
			Duration::ZERO
		}
		fn beside(&mut self, _yields: bool) {}
		fn ink(&mut self, ways: Vec<Vec<(i32, i32)>>) {
			self.ink = ways;
		}
	}
	impl Recorder {
		fn take(&mut self) -> Vec<Out> {
			std::mem::take(&mut self.sent)
		}
		/// This PC's own hand presses: the hook lifts what the controller holds and brings the
		/// cursor home.
		fn cut(&mut self) {
			(self.held, self.took, self.presses) = (None, true, true);
			self.pointer = Some(HOME);
			self.down.clear();
		}
	}

	const SCREEN: ScreenRect = ScreenRect {
		x: -1920,
		y: 0,
		width: 1920,
		height: 1080,
	};
	fn key(scan: u16, down: bool) -> Input {
		Input::Key {
			scan,
			extended: false,
			down,
		}
	}
	fn out_key(scan: u16, down: bool) -> Out {
		Out::Key {
			scan,
			extended: false,
			down,
		}
	}

	#[test]
	fn normalized_coordinates_land_on_every_pixel() {
		for (origin, size) in [
			(0, 1),
			(0, 2),
			(0, 1080),
			(-1920, 1366),
			(-1920, 1920),
			(0, 2560),
			(-3840, 7680),
			(0, 32767),
		] {
			for offset in 0..size {
				let n = i64::from(normalize(origin + offset, origin, size));
				assert!((0..=65535).contains(&n));
				// The truncating mapping Windows uses and a rounding one both land on it.
				assert_eq!(
					n * i64::from(size) / 65536,
					i64::from(offset),
					"{size} {offset}"
				);
				let rounded = ((n * i64::from(size) + 32768) / 65536).min(i64::from(size) - 1);
				assert_eq!(rounded, i64::from(offset), "{size} {offset}");
			}
			assert_eq!(normalize(origin - 5, origin, size), 0);
			assert_eq!(
				normalize(origin + size + 5, origin, size),
				normalize(origin + size - 1, origin, size)
			);
		}
	}

	#[test]
	fn fractions_map_inside_the_screen() {
		assert_eq!(pixel(0.0, -1920, 1920), -1920);
		assert_eq!(pixel(0.5, -1920, 1920), -960);
		assert_eq!(pixel(1.0, -1920, 1920), -1);
		assert_eq!(pixel(1.7, 0, 1080), 1079);
		assert_eq!(pixel(-0.2, 0, 1080), 0);
		assert_eq!(pixel(f32::NAN, 10, 1080), 10);
		assert_eq!(pixel(f32::INFINITY, 0, 1080), 1079);
		assert_eq!(pixel(0.5, 0, 0), 0);
	}

	fn to(x: f32, y: f32) -> Input {
		Input::Move {
			x,
			y,
			dx: 3,
			dy: -2,
		}
	}
	fn click(button: MouseButton, down: bool) -> Input {
		Input::Button { button, down }
	}
	const LEFT: MouseButton = MouseButton::Left;
	const RIGHT: MouseButton = MouseButton::Right;
	const HOME: (i32, i32) = (-1500, 900);
	const MOTION: Out = Out::Relative { dx: 3, dy: -2 };

	#[test]
	fn while_this_pcs_own_hand_moves_the_controllers_pointer_is_only_drawn() {
		let mut out = Recorder {
			pointer: Some(HOME),
			moving: true,
			..Recorder::default()
		};
		let mut injector = Injector::new(SCREEN);
		injector.apply_to(&mut out, to(1.0, 0.0), true, false);
		assert_eq!(injector.peer(), None);
		injector.apply_to(&mut out, to(1.0, 0.0), false, true);
		std::thread::sleep(HANDOVER);
		injector.apply_to(&mut out, to(0.5, 0.0), false, true);
		assert_eq!(injector.peer(), Some((-960, 0)));
		assert!(out.take().is_empty() && out.pointed.is_empty() && out.held.is_none());
	}

	#[test]
	fn the_cursor_follows_the_controller_while_this_pcs_own_hand_rests() {
		let mut out = Recorder {
			pointer: Some(HOME),
			..Recorder::default()
		};
		let mut injector = Injector::new(SCREEN);
		// This PC's own pointer shows its stand-in first.
		injector.apply_to(&mut out, to(0.5, 0.5), false, true);
		assert_eq!(out.held, Some((HOME, false)));
		assert!(out.pointed.is_empty());
		// Theirs came to rest meanwhile: the cursor still gets there.
		std::thread::sleep(HANDOVER);
		injector.settle_to(&mut out, false);
		injector.apply_to(&mut out, to(0.25, 0.5), false, true);
		assert_eq!(out.pointed, [(-960, 540), (-1440, 540)]);
		// A click leaves it there, so a menu that opened stays open and a second click counts.
		for down in [true, false] {
			injector.apply_to(&mut out, click(LEFT, down), false, true);
			assert_eq!(out.held, Some((HOME, down)));
		}
		assert!(!injector.restoring());
		out.take();
		// This PC's own hand moves: it has the cursor already, and nothing takes it along.
		out.held = None;
		out.took = true;
		out.moving = true;
		out.pointer = Some((-1490, 900));
		injector.apply_to(&mut out, to(0.75, 0.5), false, true);
		assert_eq!(injector.peer(), Some((-480, 540)));
		assert!(out.take().is_empty() && out.pointed.len() == 2 && out.held.is_none());
		// The controller lets go of everything: the cursor goes home at once.
		out.moving = false;
		injector.apply_to(&mut out, to(0.5, 0.5), false, true);
		std::thread::sleep(HANDOVER);
		injector.apply_to(&mut out, to(0.5, 0.5), false, true);
		injector.release_all_to(&mut out);
		assert_eq!(out.take(), [Out::Absolute { x: -1490, y: 900 }]);
		assert_eq!(injector.peer(), None);
	}

	#[test]
	fn a_hand_the_hook_misses_still_gets_its_cursor_back() {
		let mut out = Recorder {
			pointer: Some(HOME),
			..Recorder::default()
		};
		let mut injector = Injector::new(SCREEN);
		injector.apply_to(&mut out, to(0.5, 0.5), false, true);
		std::thread::sleep(HANDOVER);
		injector.apply_to(&mut out, to(0.5, 0.5), false, true);
		out.pointer = Some((-930, 550));
		injector.apply_to(&mut out, to(0.6, 0.5), false, true);
		assert_eq!(out.take(), [Out::Absolute { x: -1470, y: 910 }]);
		assert!(out.held.is_none() && out.moving);
		injector.apply_to(&mut out, to(0.7, 0.5), false, true);
		assert_eq!(out.pointed.len(), 1);
	}

	#[test]
	fn a_game_without_a_pointer_belongs_to_one_hand_at_a_time() {
		let mut out = Recorder {
			pointer: Some(HOME),
			captured: true,
			moving: true,
			..Recorder::default()
		};
		let mut injector = Injector::new(SCREEN);
		let button = |down| Out::Button {
			button: RIGHT,
			down,
		};
		injector.settle_to(&mut out, false);
		std::thread::sleep(GAME_AFTER);
		injector.settle_to(&mut out, false);
		assert!(injector.seen().locked && injector.seen().hidden);
		// While this PC's own hand turns the view, the controller's does nothing at all.
		injector.apply_to(&mut out, to(0.5, 0.5), false, true);
		injector.apply_to(&mut out, click(RIGHT, true), false, true);
		injector.apply_to(&mut out, Input::Wheel { dx: 0, dy: 120 }, false, true);
		assert!(out.take().is_empty() && injector.peer().is_none());
		// It rests: the controller turns the view, and standing still sends nothing.
		out.moving = false;
		injector.apply_to(&mut out, to(0.5, 0.5), false, true);
		assert_eq!(out.take(), [MOTION]);
		let still = Input::Move {
			x: 0.5,
			y: 0.5,
			dx: 0,
			dy: 0,
		};
		injector.apply_to(&mut out, still, false, true);
		assert!(out.take().is_empty() && out.held.is_none());
		// Holding a button they keep it, whatever this PC's own hand does. No pointer shows.
		injector.apply_to(&mut out, click(RIGHT, true), false, true);
		out.moving = true;
		out.wandered = (90, 40);
		std::thread::sleep(GAME_AFTER);
		injector.settle_to(&mut out, false);
		injector.apply_to(&mut out, to(0.6, 0.5), false, true);
		injector.apply_to(&mut out, Input::Wheel { dx: -120, dy: 240 }, false, true);
		assert_eq!(out.held, Some((HOME, true)));
		assert!(!out.shown && injector.seen().locked && injector.peer().is_none());
		injector.apply_to(&mut out, click(RIGHT, false), false, true);
		injector.settle_to(&mut out, false);
		let wheel = |horizontal, delta| Out::Wheel { horizontal, delta };
		// The cursor went nowhere: the game would take that for a turn of the head.
		assert_eq!(
			out.take(),
			[
				button(true),
				MOTION,
				wheel(false, 240),
				wheel(true, -120),
				button(false)
			]
		);
		assert!(out.held.is_none() && !injector.restoring());
		// A menu opens: both have a pointer again.
		out.captured = false;
		injector.apply_to(&mut out, to(0.5, 0.5), false, true);
		assert_eq!(injector.seen(), Seen::default());
		assert_eq!(injector.peer(), Some((-960, 540)));
		assert!(out.take().is_empty());
	}

	#[test]
	fn while_the_controller_turns_the_view_this_pcs_own_hand_moves_only_its_pointer() {
		let mut out = Recorder {
			pointer: Some(HOME),
			moving: true,
			..Recorder::default()
		};
		let mut injector = Injector::new(SCREEN);
		injector.apply_to(&mut out, to(0.5, 0.5), false, true);
		injector.apply_to(&mut out, click(RIGHT, true), false, true);
		assert!(out.held == Some((HOME, true)) && out.shown);
		// The game hides the cursor for as long as the button is held.
		out.captured = true;
		out.take();
		for _ in 0..3 {
			injector.apply_to(&mut out, to(0.6, 0.5), false, true);
			injector.settle_to(&mut out, false);
			assert_eq!(out.take(), [MOTION]);
			assert_eq!(out.held, Some((HOME, true)));
			assert!(injector.seen().locked && !injector.seen().shown);
			// However long it was held without a look at the cursor.
			std::thread::sleep(GAME_AFTER);
		}
		out.wandered = (7, -4);
		// Up again. The game shows the cursor a moment later than usual: it still goes home, to
		// where this PC's own hand moved its pointer meanwhile, and nobody is locked.
		injector.apply_to(&mut out, click(RIGHT, false), false, true);
		assert!(!injector.seen().locked);
		out.take();
		std::thread::sleep(RESTORE_AFTER);
		injector.apply_to(&mut out, to(0.7, 0.5), false, true);
		injector.settle_to(&mut out, false);
		assert!(out.take().is_empty() && injector.restoring());
		out.captured = false;
		injector.settle_to(&mut out, false);
		assert_eq!(
			out.take(),
			[Out::Absolute {
				x: HOME.0 + 7,
				y: HOME.1 - 4
			}]
		);
		assert!(out.held.is_none() && !injector.restoring());
	}

	#[test]
	fn while_this_pcs_own_hand_turns_the_view_the_controller_moves_only_their_pointer() {
		// One game hides the cursor meanwhile, another holds it in place.
		for captured in [true, false] {
			let mut out = Recorder {
				pointer: Some(HOME),
				presses: true,
				captured,
				..Recorder::default()
			};
			let mut injector = Injector::new(SCREEN);
			for x in [0.5, 0.625, 0.75] {
				injector.apply_to(&mut out, to(x, 0.5), false, true);
				injector.apply_to(&mut out, click(RIGHT, true), false, true);
				injector.apply_to(&mut out, Input::Wheel { dx: 0, dy: 120 }, false, true);
				injector.settle_to(&mut out, false);
				std::thread::sleep(GAME_AFTER / 2);
			}
			assert!(out.take().is_empty() && out.held.is_none() && out.pointed.is_empty());
			assert_eq!(injector.peer(), Some((-480, 540)));
			assert!(!injector.seen().locked && injector.seen().hidden == captured);
			// Theirs again, and the press that waited gets through.
			(out.presses, out.captured) = (false, false);
			injector.settle_to(&mut out, false);
			injector.sync_held_to(&mut out, &[], &[RIGHT], false, true);
			assert_eq!(
				out.take(),
				[
					Out::Absolute { x: -480, y: 540 },
					Out::Button {
						button: RIGHT,
						down: true
					}
				]
			);
		}
	}

	#[test]
	fn the_controller_cannot_turn_this_pc_off() {
		let mut out = Recorder {
			pointer: Some(HOME),
			target: Target::Power,
			..Recorder::default()
		};
		let mut injector = Injector::new(SCREEN);
		let refused = |injector: &mut Injector| std::mem::take(&mut injector.refused).power;
		injector.apply_to(&mut out, to(0.5, 0.5), true, true);
		injector.apply_to(&mut out, click(MouseButton::Left, true), true, true);
		assert!(refused(&mut injector));
		injector.apply_to(&mut out, click(MouseButton::Left, false), true, true);
		injector.sync_held_to(&mut out, &[], &[MouseButton::Left], true, true);
		assert!(out.take().is_empty() && refused(&mut injector));
		// Nor by the keyboard, though they may still leave the button with Tab.
		(out.target, out.power) = (Target::Open, true);
		for scan in PRESSES {
			injector.apply_to(&mut out, key(scan, true), true, true);
			assert!(out.take().is_empty() && refused(&mut injector));
		}
		injector.apply_to(&mut out, key(TAB, true), true, true);
		assert_eq!(out.take(), [out_key(TAB, true)]);
		out.power = false;
		for scan in POWER_KEYS {
			let special = Input::Key {
				scan,
				extended: true,
				down: true,
			};
			injector.apply_to(&mut out, special, true, true);
			injector.sync_held_to(&mut out, &[(TAB, false), (scan, true)], &[], true, true);
			assert!(out.take().is_empty() && refused(&mut injector));
		}
		injector.apply_to(&mut out, key(PRESSES[0], true), true, true);
		assert_eq!(out.take(), [out_key(PRESSES[0], true)]);
		assert!(!refused(&mut injector));
	}

	#[test]
	fn a_cursor_hidden_by_typing_comes_back_with_motion() {
		let mut out = Recorder {
			pointer: Some(HOME),
			captured: true,
			..Recorder::default()
		};
		let mut injector = Injector::new(SCREEN);
		injector.apply_to(&mut out, to(0.5, 0.5), false, true);
		assert_eq!(out.take(), [MOTION]);
		assert_eq!(out.held, Some((HOME, false)));
		out.captured = false;
		std::thread::sleep(HANDOVER);
		injector.apply_to(&mut out, to(0.6, 0.5), false, true);
		assert_eq!(out.pointed, [(-768, 540)]);
	}

	fn press(button: MouseButton, down: bool) -> Out {
		Out::Button { button, down }
	}
	fn at(x: i32, y: i32) -> Out {
		Out::Absolute { x, y }
	}

	#[test]
	fn what_the_controller_draws_while_this_pcs_own_hand_draws_waits_whole_for_its_turn() {
		let mut out = Recorder {
			pointer: Some(HOME),
			presses: true,
			..Recorder::default()
		};
		let mut injector = Injector::new(SCREEN);
		injector.apply_to(&mut out, to(0.5, 0.5), false, true);
		// A stroke with one corner, then a click with the other button. The wheel is left out.
		injector.apply_to(&mut out, click(LEFT, true), false, true);
		injector.sync_held_to(&mut out, &[], &[LEFT], false, true);
		for x in [0.45, 0.4, 0.3, 0.25] {
			injector.apply_to(&mut out, to(x, 0.5), false, true);
		}
		injector.apply_to(&mut out, to(0.25, 0.25), false, true);
		injector.apply_to(&mut out, Input::Wheel { dx: 0, dy: 120 }, false, true);
		injector.apply_to(&mut out, click(LEFT, false), false, true);
		injector.apply_to(&mut out, to(0.75, 0.5), false, true);
		injector.apply_to(&mut out, click(RIGHT, true), false, true);
		// The release got lost: the snapshot tells.
		injector.sync_held_to(&mut out, &[], &[], false, true);
		for _ in 0..3 {
			injector.settle_to(&mut out, false);
		}
		// This PC's own hand feels nothing of it; the controller's pointer went on, and both see
		// what waits.
		assert!(out.take().is_empty() && out.pointed.is_empty() && out.held.is_none());
		assert_eq!(injector.peer(), Some((-480, 540)));
		assert!(injector.restoring() && !injector.seen().locked);
		let way = vec![(-960, 540), (-1440, 540), (-1440, 270)];
		assert_eq!(out.ink, [way, vec![(-480, 540)]]);
		// It lets go: one after the other, each from down to up.
		out.presses = false;
		for _ in 0..8 {
			injector.settle_to(&mut out, false);
		}
		assert_eq!(
			out.take(),
			[
				at(-960, 540),
				press(LEFT, true),
				at(-1440, 540),
				at(-1440, 270),
				press(LEFT, false),
				at(-480, 540),
				press(RIGHT, true),
				press(RIGHT, false),
			]
		);
		assert!(out.ink.is_empty());
		assert_eq!(injector.take_waited(), (2, 0));
	}

	#[test]
	fn a_stroke_cut_by_this_pcs_own_hand_goes_on_after_it_and_then_follows_the_controller() {
		for draws in [true, false] {
			let mut out = Recorder {
				pointer: Some(HOME),
				draws,
				..Recorder::default()
			};
			let mut injector = Injector::new(SCREEN);
			injector.apply_to(&mut out, to(0.5, 0.5), false, true);
			injector.apply_to(&mut out, click(LEFT, true), false, true);
			injector.apply_to(&mut out, to(0.25, 0.5), false, true);
			out.take();
			// This PC's own hand presses: the hook lifted the button and brought the cursor home.
			out.cut();
			injector.apply_to(&mut out, to(0.25, 0.25), false, true);
			injector.sync_held_to(&mut out, &[], &[LEFT], false, true);
			assert!(out.take().is_empty());
			assert_eq!(injector.peer(), Some((-1440, 270)));
			out.presses = false;
			for _ in 0..5 {
				injector.settle_to(&mut out, false);
			}
			injector.sync_held_to(&mut out, &[], &[LEFT], false, true);
			if draws {
				// From a bit before it was cut, once the cursor there still draws, up to the
				// controller's pointer, and live from there.
				let there = at(-960, 540);
				let rest = [at(-1440, 540), at(-1440, 270)];
				let made = [&[there, there, press(LEFT, true)][..], &rest].concat();
				assert_eq!(out.take(), made);
				assert!(out.ink.is_empty() && !injector.restoring());
				injector.apply_to(&mut out, to(0.5, 0.25), false, true);
				injector.apply_to(&mut out, click(LEFT, false), false, true);
				assert_eq!(out.take(), [at(-960, 270), press(LEFT, false)]);
			} else {
				// A file that was dropped is not picked up again until they press again.
				injector.apply_to(&mut out, click(LEFT, false), false, true);
				assert!(out.take().is_empty() && out.ink.is_empty());
				injector.apply_to(&mut out, click(LEFT, true), false, true);
				assert_eq!(out.take(), [at(-1440, 270), press(LEFT, true)]);
			}
		}
	}

	#[test]
	fn a_waiting_stroke_cut_on_its_way_is_not_lost_and_the_next_one_keeps_its_turn() {
		let mut out = Recorder {
			pointer: Some(HOME),
			presses: true,
			draws: true,
			..Recorder::default()
		};
		let mut injector = Injector::new(SCREEN);
		for y in [0.5, 0.25] {
			injector.apply_to(&mut out, to(0.5, y), false, true);
			injector.apply_to(&mut out, click(LEFT, true), false, true);
			injector.apply_to(&mut out, to(0.25, y), false, true);
			injector.apply_to(&mut out, to(0.25, 0.75), false, true);
			injector.apply_to(&mut out, click(LEFT, false), false, true);
		}
		out.presses = false;
		injector.settle_to(&mut out, false);
		injector.settle_to(&mut out, false);
		assert_eq!(
			out.take(),
			[at(-960, 540), press(LEFT, true), at(-1440, 540)]
		);
		// The snapshot without the button does not lift what is being made.
		injector.sync_held_to(&mut out, &[], &[], false, true);
		assert!(out.take().is_empty());
		out.cut();
		injector.settle_to(&mut out, false);
		assert!(out.take().is_empty() && out.ink.len() == 2);
		out.presses = false;
		for _ in 0..9 {
			injector.settle_to(&mut out, false);
		}
		assert_eq!(
			out.take(),
			[
				at(-960, 540),
				at(-960, 540),
				press(LEFT, true),
				at(-1440, 540),
				at(-1440, 810),
				press(LEFT, false),
				at(-960, 270),
				press(LEFT, true),
				at(-1440, 270),
				at(-1440, 810),
				press(LEFT, false),
			]
		);
	}

	/// The controller's left button went down in the middle, moved to these heights and up again
	/// when it `ends`, all while this PC's own hand held a button. That one is up by now.
	fn waited(out: &mut Recorder, button: MouseButton, ways: &[f32], ends: bool) -> Injector {
		(out.pointer, out.presses) = (Some(HOME), true);
		let mut injector = Injector::new(SCREEN);
		injector.apply_to(out, to(0.5, 0.5), true, true);
		injector.apply_to(out, click(button, true), true, true);
		for &y in ways {
			injector.apply_to(out, to(0.5, y), true, true);
		}
		if ends {
			injector.apply_to(out, click(button, false), true, true);
		}
		assert!(out.take().is_empty());
		out.presses = false;
		injector
	}
	fn settled(injector: &mut Injector, out: &mut Recorder, times: usize) -> Vec<Out> {
		for _ in 0..times {
			injector.settle_to(out, false);
		}
		out.take()
	}

	#[test]
	fn what_waited_is_checked_again_so_it_never_lands_on_leech() {
		for target in [Target::Own, Target::Power] {
			let mut out = Recorder::default();
			let mut injector = waited(&mut out, LEFT, &[0.25], true);
			out.target = target;
			assert!(settled(&mut injector, &mut out, 5).is_empty() && out.ink.is_empty());
			let refused = injector.take_refused();
			assert!(refused.own || refused.power);
			// A line cut while the pointer was over Leech, in a window that lies there by now.
			let mut out = Recorder {
				pointer: Some(HOME),
				draws: true,
				..Recorder::default()
			};
			let mut injector = Injector::new(SCREEN);
			injector.apply_to(&mut out, to(0.5, 0.5), false, true);
			injector.apply_to(&mut out, click(LEFT, true), false, true);
			injector.apply_to(&mut out, to(0.25, 0.5), false, true);
			out.take();
			out.cut();
			(out.presses, out.target) = (false, target);
			assert!(settled(&mut injector, &mut out, 5).is_empty());
			injector.sync_held_to(&mut out, &[], &[LEFT], false, true);
			assert!(settled(&mut injector, &mut out, 5).is_empty() && out.down.is_empty());
		}
	}

	#[test]
	fn a_second_click_of_this_pcs_own_hand_comes_before_what_waits() {
		let mut out = Recorder {
			busy: true,
			..Recorder::default()
		};
		let mut injector = waited(&mut out, LEFT, &[], true);
		// A press made just then waits as well.
		injector.apply_to(&mut out, click(RIGHT, true), false, true);
		injector.apply_to(&mut out, click(RIGHT, false), false, true);
		assert!(settled(&mut injector, &mut out, 5).is_empty() && out.ink.len() == 2);
		out.busy = false;
		let middle = at(-960, 540);
		assert_eq!(
			settled(&mut injector, &mut out, 5),
			[
				middle,
				press(LEFT, true),
				press(LEFT, false),
				middle,
				press(RIGHT, true),
				press(RIGHT, false)
			]
		);
	}

	#[test]
	fn the_cursor_never_stays_away_when_a_cut_line_does_not_go_on() {
		const SHIFT: u16 = 0x2A;
		for ends in [true, false] {
			let mut out = Recorder {
				pointer: Some(HOME),
				moving: true,
				draws: true,
				..Recorder::default()
			};
			let mut injector = Injector::new(SCREEN);
			injector.apply_to(&mut out, to(0.5, 0.5), true, true);
			injector.apply_to(&mut out, click(RIGHT, true), true, true);
			injector.apply_to(&mut out, to(0.25, 0.5), true, true);
			out.take();
			out.cut();
			out.presses = false;
			// The cursor is where the line goes on, but the controller lets go or holds Shift.
			assert_eq!(settled(&mut injector, &mut out, 1), [at(-1440, 540)]);
			assert!(out.held.is_some());
			if ends {
				injector.apply_to(&mut out, to(0.5, 0.25), true, true);
				injector.apply_to(&mut out, click(RIGHT, false), true, true);
			} else {
				injector.apply_to(&mut out, key(SHIFT, true), true, true);
			}
			out.take();
			assert!(settled(&mut injector, &mut out, 3).is_empty());
			std::thread::sleep(RESTORE_AFTER + Duration::from_millis(5));
			assert_eq!(settled(&mut injector, &mut out, 3), [at(HOME.0, HOME.1)]);
			assert!(out.held.is_none() && out.down.is_empty());
			if !ends {
				// Shift goes up: it lands anew and goes on.
				injector.apply_to(&mut out, key(SHIFT, false), true, true);
				out.take();
				let there = at(-1440, 540);
				let goes_on = [there, there, press(RIGHT, true)];
				assert_eq!(settled(&mut injector, &mut out, 4), goes_on);
			}
		}
	}

	#[test]
	fn a_cut_line_does_not_go_on_where_the_cursor_no_longer_draws() {
		let mut out = Recorder {
			pointer: Some(HOME),
			draws: true,
			..Recorder::default()
		};
		let mut injector = Injector::new(SCREEN);
		injector.apply_to(&mut out, to(0.5, 0.5), false, true);
		injector.apply_to(&mut out, click(LEFT, true), false, true);
		injector.apply_to(&mut out, to(0.25, 0.5), false, true);
		out.take();
		out.cut();
		// Over the tools beside the canvas, in the same window.
		(out.presses, out.draws) = (false, false);
		assert_eq!(settled(&mut injector, &mut out, 4), [at(-960, 540)]);
		assert!(out.down.is_empty() && out.ink.is_empty());
		// The cursor goes on to the controller's pointer.
		injector.apply_to(&mut out, to(0.75, 0.5), false, true);
		std::thread::sleep(HANDOVER + Duration::from_millis(5));
		injector.settle_to(&mut out, false);
		assert_eq!(out.pointed.last(), Some(&(-480, 540)));
	}

	#[test]
	fn a_cut_line_goes_on_while_the_controller_moves_and_never_begins_in_another_window() {
		let cut = |button, beside| {
			let mut out = Recorder {
				pointer: Some(HOME),
				draws: true,
				beside,
				..Recorder::default()
			};
			let mut injector = Injector::new(SCREEN);
			injector.apply_to(&mut out, to(0.5, 0.5), true, true);
			injector.apply_to(&mut out, click(button, true), true, true);
			// The drag began in this window, whatever lies there by now.
			injector.drag.window = out.window;
			injector.apply_to(&mut out, to(0.25, 0.5), true, true);
			out.take();
			out.cut();
			out.presses = false;
			(out, injector)
		};
		// Drawn with the right button, the way is not kept, and their pointer never rests.
		let (mut out, mut injector) = cut(RIGHT, None);
		for step in 0..4 {
			let x = 0.3 + step as f32 / 100.0;
			injector.apply_to(&mut out, to(x, 0.5), true, true);
			injector.settle_to(&mut out, false);
		}
		assert_eq!(out.down, [RIGHT]);
		// A moment ago the line was over another window.
		let (mut out, mut injector) = cut(LEFT, Some((-960, 540)));
		let there = at(-1440, 540);
		assert_eq!(
			settled(&mut injector, &mut out, 3),
			[there, there, press(LEFT, true)]
		);
	}

	#[test]
	fn a_view_the_controller_turns_after_waiting_gets_one_press_and_their_motion() {
		// One game hides the cursor when the button goes down, another holds it in place.
		for hides in [true, false] {
			let mut out = Recorder {
				pins: !hides,
				..Recorder::default()
			};
			let mut injector = waited(&mut out, RIGHT, &[0.25], false);
			let begins = settled(&mut injector, &mut out, 1);
			assert_eq!(begins, [at(-960, 270), press(RIGHT, true)]);
			out.captured = hides;
			std::thread::sleep(ARRIVED + Duration::from_millis(2));
			assert!(settled(&mut injector, &mut out, 3).is_empty());
			injector.sync_held_to(&mut out, &[], &[RIGHT], false, true);
			injector.apply_to(&mut out, to(0.6, 0.25), false, true);
			assert_eq!(out.take(), [MOTION]);
			assert!(injector.seen().locked && out.down == [RIGHT] && out.ink.is_empty());
			injector.apply_to(&mut out, click(RIGHT, false), false, true);
			assert_eq!(out.take(), [press(RIGHT, false)]);
		}
	}

	#[test]
	fn a_drag_that_waited_does_not_spin_the_view_of_a_game() {
		let mut out = Recorder {
			pins: true,
			..Recorder::default()
		};
		let ways = [0.25, 0.75, 0.25, 0.75];
		let mut injector = waited(&mut out, LEFT, &ways, true);
		injector.settle_to(&mut out, false);
		std::thread::sleep(ARRIVED + Duration::from_millis(2));
		let rest = settled(&mut injector, &mut out, 8);
		assert_eq!(rest.last(), Some(&press(LEFT, false)), "{rest:?}");
		assert!(rest.len() <= 4 && out.ink.is_empty() && injector.waiting.is_empty());
	}

	#[test]
	fn a_forgotten_press_still_held_waits_for_the_next_one() {
		let mut out = Recorder::default();
		let mut injector = waited(&mut out, LEFT, &[0.25], false);
		out.window = 2;
		assert!(settled(&mut injector, &mut out, 2).is_empty());
		injector.sync_held_to(&mut out, &[], &[LEFT], false, true);
		assert!(settled(&mut injector, &mut out, 2).is_empty());
		injector.apply_to(&mut out, click(LEFT, false), false, true);
		injector.apply_to(&mut out, click(LEFT, true), false, true);
		assert_eq!(out.take(), [at(-960, 270), press(LEFT, true)]);
	}

	#[test]
	fn a_stroke_cut_right_after_its_press_begins_again_but_a_click_is_done() {
		for (ways, again) in [(&[][..], false), (&[0.25][..], true)] {
			let mut out = Recorder::default();
			let mut injector = waited(&mut out, LEFT, ways, true);
			let begins = [at(-960, 540), press(LEFT, true)];
			assert_eq!(settled(&mut injector, &mut out, 1), begins);
			out.cut();
			assert!(settled(&mut injector, &mut out, 2).is_empty());
			out.presses = false;
			let rest = settled(&mut injector, &mut out, 5);
			if again {
				assert_eq!(rest[..2], begins);
				assert_eq!(rest[2..], [at(-960, 270), press(LEFT, false)]);
			} else {
				assert!(rest.is_empty());
			}
			assert!(out.down.is_empty());
		}
	}

	#[test]
	fn a_click_with_ctrl_is_never_made_without_it() {
		const CTRL: u16 = 0x1D;
		for holds in [true, false] {
			let mut out = Recorder {
				pointer: Some(HOME),
				presses: true,
				..Recorder::default()
			};
			let mut injector = Injector::new(SCREEN);
			injector.apply_to(&mut out, to(0.5, 0.5), true, true);
			injector.apply_to(&mut out, key(CTRL, true), true, true);
			injector.apply_to(&mut out, click(LEFT, true), true, true);
			injector.apply_to(&mut out, click(LEFT, false), true, true);
			if !holds {
				injector.apply_to(&mut out, key(CTRL, false), true, true);
			}
			out.take();
			out.presses = false;
			let made = settled(&mut injector, &mut out, 4);
			assert_eq!(made.len(), if holds { 3 } else { 0 });
			assert_eq!(injector.take_waited(), (1, u32::from(!holds)));
		}
		// The other way round it waits until Ctrl is up.
		let mut out = Recorder::default();
		let mut injector = waited(&mut out, LEFT, &[], true);
		injector.apply_to(&mut out, key(CTRL, true), true, true);
		out.take();
		assert!(settled(&mut injector, &mut out, 3).is_empty());
		injector.apply_to(&mut out, key(CTRL, false), true, true);
		assert_eq!(settled(&mut injector, &mut out, 4).len(), 4);
	}

	#[test]
	fn what_waits_is_forgotten_with_its_window_or_the_controllers_leave() {
		for (window, leaves, hides) in [(2, false, false), (1, true, false), (1, false, true)] {
			let mut out = Recorder {
				pointer: Some(HOME),
				presses: true,
				..Recorder::default()
			};
			let mut injector = Injector::new(SCREEN);
			injector.apply_to(&mut out, to(0.5, 0.5), false, true);
			injector.apply_to(&mut out, click(LEFT, true), false, true);
			injector.apply_to(&mut out, click(LEFT, false), false, true);
			// A view turned meanwhile is over as well.
			injector.apply_to(&mut out, click(RIGHT, true), false, true);
			injector.apply_to(&mut out, to(0.75, 0.5), false, true);
			injector.apply_to(&mut out, click(RIGHT, false), false, true);
			assert_eq!((out.ink.len(), injector.take_waited()), (1, (2, 1)));
			(out.window, out.captured) = (window, hides);
			if leaves {
				injector.release_all_to(&mut out);
			}
			out.presses = false;
			for _ in 0..4 {
				injector.settle_to(&mut out, false);
			}
			assert!(out.take().is_empty() && out.ink.is_empty());
			assert_eq!(injector.take_waited(), (0, 1));
		}
	}

	#[test]
	fn a_waiting_way_keeps_its_shape_with_few_points() {
		let mut stroke = Stroke::new(LEFT, (500, 300), 1);
		let circle: Vec<(i32, i32)> = (0..=360)
			.map(|step| {
				let turn = f64::from(step).to_radians();
				(
					300 + (200.0 * turn.cos()) as i32,
					300 + (200.0 * turn.sin()) as i32,
				)
			})
			.collect();
		for &point in &circle {
			stroke.to(point);
		}
		assert!(
			(40..110).contains(&stroke.path.len()),
			"{}",
			stroke.path.len()
		);
		assert_eq!(stroke.path.last(), circle.last());
		for &point in &circle {
			assert!(
				stroke
					.path
					.windows(2)
					.any(|way| on_way(way[0], way[1], point)),
				"{point:?}"
			);
		}
		// Round to the eye: no corner turns by more than this.
		let turns = |way: &[(i32, i32)]| {
			let of =
				|a: (i32, i32), b: (i32, i32)| f64::from(b.1 - a.1).atan2(f64::from(b.0 - a.0));
			let turn = (of(way[1], way[2]) - of(way[0], way[1])).to_degrees().abs();
			turn.min(360.0 - turn)
		};
		let sharpest = stroke.path.windows(3).map(turns).fold(0.0, f64::max);
		assert!(sharpest < 12.0, "{sharpest}");
		// A zigzag keeps its tips, and its straight parts cost next to nothing.
		let tips = [(0, 0), (90, 217), (180, 0), (270, 217)];
		let mut stroke = Stroke::new(LEFT, tips[0], 1);
		for way in tips.windows(2) {
			for step in 1..=50 {
				let share = |from: i32, to: i32| from + (to - from) * step / 50;
				stroke.to((share(way[0].0, way[1].0), share(way[0].1, way[1].1)));
			}
		}
		assert!(tips.iter().all(|tip| stroke.path.contains(tip)));
		assert!(stroke.path.len() <= 12, "{:?}", stroke.path);
	}

	#[test]
	fn the_controller_borrows_the_cursor_while_this_pcs_own_hand_moves() {
		let mut out = Recorder {
			pointer: Some(HOME),
			moving: true,
			..Recorder::default()
		};
		let mut injector = Injector::new(SCREEN);
		let wait = || std::thread::sleep(RESTORE_AFTER + Duration::from_millis(5));
		injector.apply_to(&mut out, to(0.5, 0.5), false, true);
		// A click goes where the controller points; held, the cursor follows: a drag.
		injector.apply_to(&mut out, click(LEFT, true), false, true);
		injector.apply_to(&mut out, to(0.25, 0.5), false, true);
		injector.apply_to(&mut out, click(LEFT, false), false, true);
		assert_eq!(
			out.take(),
			[
				Out::Absolute { x: -960, y: 540 },
				Out::Button {
					button: LEFT,
					down: true
				},
				Out::Absolute { x: -1440, y: 540 },
				Out::Button {
					button: LEFT,
					down: false
				}
			]
		);
		assert!(injector.restoring());
		// Moving on leaves the cursor where the drag ended, until it goes home: as far as this
		// PC's own hand moved meanwhile.
		injector.apply_to(&mut out, to(0.75, 0.5), false, true);
		injector.settle_to(&mut out, false);
		assert!(out.take().is_empty() && out.pointed.is_empty());
		out.wandered = (40, 0);
		wait();
		injector.settle_to(&mut out, false);
		assert_eq!(out.take(), [Out::Absolute { x: -1460, y: 900 }]);
		assert!(!injector.restoring() && out.held.is_none());
		// The wheel scrolls under the controller's pointer.
		out.wandered = (0, 0);
		injector.apply_to(&mut out, Input::Wheel { dx: 0, dy: 120 }, false, true);
		assert_eq!(
			out.take(),
			[
				Out::Absolute { x: -480, y: 540 },
				Out::Wheel {
					horizontal: false,
					delta: 120
				}
			]
		);
		wait();
		injector.settle_to(&mut out, false);
		assert_eq!(out.take(), [Out::Absolute { x: -1460, y: 900 }]);
	}

	#[test]
	fn a_drag_whose_pointer_is_put_back_turns_into_motion() {
		let mut out = Recorder::default();
		let mut injector = Injector::new(SCREEN);
		let right = |down| Input::Button {
			button: MouseButton::Right,
			down,
		};
		let moved = |x| Input::Move {
			x,
			y: 0.5,
			dx: 5,
			dy: 0,
		};
		let settle = || std::thread::sleep(ARRIVED + Duration::from_millis(2));
		let (middle, motion) = ((-960, 540), Out::Relative { dx: 5, dy: 0 });
		let pinned = |injector: &mut Injector, out: &mut Recorder, x| {
			injector.apply_to(out, moved(x), true, true);
			out.take() == [motion]
		};
		// No button, or a desktop where the pointer stays where the drag takes it: places.
		out.pointer = Some((-100, 10));
		assert!(!pinned(&mut injector, &mut out, 0.5));
		settle();
		assert!(!pinned(&mut injector, &mut out, 0.5));
		injector.apply_to(&mut out, right(true), true, true);
		out.take();
		out.pointer = Some(middle);
		assert!(!pinned(&mut injector, &mut out, 0.6));
		out.pointer = Some((-768, 541));
		settle();
		assert!(!pinned(&mut injector, &mut out, 0.7));
		// Not there yet is not put back.
		assert!(!pinned(&mut injector, &mut out, 0.8));
		assert!(!injector.seen().locked);
		// A game puts it back where the drag began.
		out.pointer = Some(middle);
		settle();
		assert!(
			pinned(&mut injector, &mut out, 0.9) && injector.seen().locked && injector.seen().shown
		);
		assert!(pinned(&mut injector, &mut out, 0.9));
		injector.apply_to(&mut out, right(false), true, true);
		out.take();
		assert!(!injector.seen().locked && !pinned(&mut injector, &mut out, 0.5));
	}

	#[test]
	fn keys_track_held_state_and_pass_auto_repeat() {
		let mut out = Recorder::default();
		let mut injector = Injector::new(SCREEN);
		// No permission, unknown key-up and scan 0 inject nothing.
		injector.apply_to(&mut out, key(0x1E, true), false, true);
		injector.apply_to(&mut out, key(0x1E, false), true, true);
		injector.apply_to(&mut out, key(0, true), true, true);
		assert!(out.take().is_empty());
		injector.apply_to(&mut out, key(0x1E, true), true, false);
		injector.apply_to(&mut out, key(0x1E, true), true, false);
		assert_eq!(out.take(), [out_key(0x1E, true), out_key(0x1E, true)]);
		assert_eq!(injector.keys, [(0x1E, false)]);
		// Releasing a held key works even after the permission is gone.
		injector.apply_to(&mut out, key(0x1E, false), false, false);
		injector.apply_to(&mut out, key(0x1E, false), true, false);
		assert_eq!(out.take(), [out_key(0x1E, false)]);
		assert!(injector.keys.is_empty());
		// Left and right Ctrl differ only by the extended bit.
		let right_ctrl = Input::Key {
			scan: 0x1D,
			extended: true,
			down: true,
		};
		injector.apply_to(&mut out, right_ctrl, true, false);
		injector.apply_to(&mut out, key(0x1D, false), true, false);
		assert_eq!(
			out.take(),
			[Out::Key {
				scan: 0x1D,
				extended: true,
				down: true
			}]
		);
		assert_eq!(injector.keys, [(0x1D, true)]);
		injector.keys.clear();
		for scan in 1..=200 {
			injector.apply_to(&mut out, key(scan, true), true, false);
		}
		assert_eq!(injector.keys.len(), MAX_HELD_KEYS);
		injector.keys.clear();
	}

	#[test]
	fn buttons_never_repeat_and_release_all_lets_go() {
		let mut out = Recorder::default();
		let mut injector = Injector::new(SCREEN);
		let press = |button, down| Input::Button { button, down };
		injector.apply_to(&mut out, press(MouseButton::Back, true), true, true);
		injector.apply_to(&mut out, press(MouseButton::Back, true), true, true);
		injector.apply_to(&mut out, press(MouseButton::Left, false), true, true);
		injector.apply_to(&mut out, press(MouseButton::Right, true), true, false);
		injector.apply_to(&mut out, key(0x2A, true), true, true);
		assert_eq!(
			out.take(),
			[
				Out::Button {
					button: MouseButton::Back,
					down: true
				},
				out_key(0x2A, true)
			]
		);
		injector.release_all_to(&mut out);
		assert_eq!(
			out.take(),
			[
				out_key(0x2A, false),
				Out::Button {
					button: MouseButton::Back,
					down: false
				}
			]
		);
		injector.release_all_to(&mut out);
		assert!(out.take().is_empty());
	}

	#[test]
	fn sync_repairs_lost_presses_and_releases() {
		let mut out = Recorder::default();
		let mut injector = Injector::new(SCREEN);
		injector.apply_to(&mut out, key(0x11, true), true, true);
		injector.apply_to(
			&mut out,
			Input::Button {
				button: MouseButton::Left,
				down: true,
			},
			true,
			true,
		);
		out.take();
		// W's up and A's down were lost; the right button's down too.
		injector.sync_held_to(
			&mut out,
			&[(0x1E, false), (0x1E, false)],
			&[MouseButton::Left, MouseButton::Right],
			true,
			true,
		);
		assert_eq!(
			out.take(),
			[
				out_key(0x11, false),
				out_key(0x1E, true),
				Out::Button {
					button: MouseButton::Right,
					down: true
				}
			]
		);
		// In line already: nothing to do.
		injector.sync_held_to(
			&mut out,
			&[(0x1E, false)],
			&[MouseButton::Right, MouseButton::Left],
			true,
			true,
		);
		assert!(out.take().is_empty());
		// A kind that is not allowed is released and never pressed.
		injector.sync_held_to(
			&mut out,
			&[(0x1E, false), (0x20, false)],
			&[MouseButton::Left, MouseButton::Right],
			false,
			true,
		);
		assert_eq!(out.take(), [out_key(0x1E, false)]);
		injector.release_all_to(&mut out);
		assert_eq!(out.take().len(), 2);
	}

	#[test]
	fn leech_itself_takes_no_presses_and_admin_apps_are_noted() {
		let mut out = Recorder {
			target: Target::Own,
			..Recorder::default()
		};
		let mut injector = Injector::new(SCREEN);
		let left = |down| Input::Button {
			button: MouseButton::Left,
			down,
		};
		injector.apply_to(&mut out, left(true), true, true);
		injector.apply_to(&mut out, key(0x1E, true), true, true);
		injector.apply_to(&mut out, Input::Wheel { dx: 0, dy: 120 }, true, true);
		injector.sync_held_to(&mut out, &[(0x1E, false)], &[MouseButton::Left], true, true);
		// Their ups have nothing to lift; pointing at Leech is fine.
		injector.apply_to(&mut out, left(false), true, true);
		injector.apply_to(&mut out, key(0x1E, false), true, true);
		let moved = Input::Move {
			x: 0.0,
			y: 0.0,
			dx: 0,
			dy: 0,
		};
		injector.apply_to(&mut out, moved, true, true);
		assert!(out.take().is_empty());
		assert_eq!(injector.peer(), Some((-1920, 0)));
		assert_eq!(
			injector.take_refused(),
			Refused {
				own: true,
				..Refused::default()
			}
		);
		assert_eq!(injector.take_refused(), Refused::default());
		// A key held before Leech came to the front still repeats and lifts.
		out.target = Target::Open;
		injector.apply_to(&mut out, key(0x1E, true), true, true);
		out.target = Target::Own;
		injector.apply_to(&mut out, key(0x1E, true), true, true);
		injector.apply_to(&mut out, key(0x1E, false), true, true);
		assert_eq!(
			out.take(),
			[
				out_key(0x1E, true),
				out_key(0x1E, true),
				out_key(0x1E, false)
			]
		);
		// Alt+Tab still switches away from Leech; Alt+F4 does not close it.
		for (scan, down) in [(0x38, true), (0x0F, true), (0x0F, false), (0x3E, true)] {
			injector.apply_to(&mut out, key(scan, down), true, true);
		}
		assert_eq!(
			out.take(),
			[
				out_key(0x38, true),
				out_key(0x0F, true),
				out_key(0x0F, false)
			]
		);
		assert!(injector.take_refused().own);
		injector.apply_to(&mut out, key(0x38, false), true, true);
		assert_eq!(out.take(), [out_key(0x38, false)]);
		// Admin apps get the input anyway, and it is noted.
		out.target = Target::Elevated;
		injector.apply_to(&mut out, left(true), true, true);
		assert_eq!(
			out.take(),
			[
				Out::Absolute { x: -1920, y: 0 },
				Out::Button {
					button: MouseButton::Left,
					down: true
				}
			]
		);
		assert!(injector.take_refused().elevated);
		injector.release_all_to(&mut out);
	}

	#[test]
	fn the_helper_opens_admin_apps_but_never_leech() {
		for (target, helper, routed) in [
			(Target::Open, false, Target::Open),
			(Target::Open, true, Target::Open),
			(Target::Own, false, Target::Own),
			(Target::Own, true, Target::Own),
			(Target::Elevated, false, Target::Elevated),
			(Target::Elevated, true, Target::Open),
		] {
			assert_eq!(route(target, helper), routed, "{target:?} {helper}");
		}
	}

	/// This test binary runs at the same level as itself.
	#[cfg(target_os = "windows")]
	#[test]
	fn this_process_reads_its_own_integrity() {
		assert!(windows_input::integrity_of_self().is_some());
	}

	#[cfg(target_os = "windows")]
	#[test]
	fn windows_events_carry_the_right_flags() {
		use windows::Win32::UI::Input::KeyboardAndMouse::{
			INPUT_KEYBOARD, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE,
			MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_VIRTUALDESK,
			MOUSEEVENTF_WHEEL, MOUSEEVENTF_XUP,
		};
		let desk = windows_input::Desk {
			x: -1920,
			y: 0,
			width: 3840,
			height: 1080,
			swapped: true,
		};
		let mouse = |event| {
			// SAFETY: to_input fills the mouse member for mouse events.
			unsafe { windows_input::to_input(event, desk).Anonymous.mi }
		};
		let moved = mouse(Out::Absolute { x: 1919, y: 1079 });
		assert_eq!(
			moved.dwFlags,
			MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK
		);
		assert_eq!(((moved.dx * 3840) >> 16) - 1920, 1919);
		assert_eq!((moved.dy * 1080) >> 16, 1079);
		let left = mouse(Out::Button {
			button: MouseButton::Left,
			down: true,
		});
		assert_eq!(left.dwFlags, MOUSEEVENTF_RIGHTDOWN);
		let back = mouse(Out::Button {
			button: MouseButton::Back,
			down: false,
		});
		assert_eq!((back.dwFlags, back.mouseData), (MOUSEEVENTF_XUP, 1));
		let wheel = mouse(Out::Wheel {
			horizontal: false,
			delta: -120,
		});
		assert_eq!(
			(wheel.dwFlags, wheel.mouseData as i32),
			(MOUSEEVENTF_WHEEL, -120)
		);
		let input = windows_input::to_input(
			Out::Key {
				scan: 0x1D,
				extended: true,
				down: false,
			},
			desk,
		);
		assert_eq!(input.r#type, INPUT_KEYBOARD);
		// SAFETY: to_input fills the keyboard member for key events.
		let key = unsafe { input.Anonymous.ki };
		assert_eq!(key.wScan, 0x1D);
		assert_eq!(
			key.dwFlags,
			KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP
		);
	}
}
