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
}
/// By then the pointer is where it was put, through the administrator helper too.
const ARRIVED: Duration = Duration::from_millis(12);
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

	/// The host's cursor waits to go back after the controller's click or wheel.
	pub fn restoring(&self) -> bool {
		self.lent.is_some_and(|lent| lent.due.is_some())
	}

	/// Gives the host its cursor back once the controller is done with it.
	pub fn settle(&mut self) {
		self.on_system(|injector, out| injector.settle_to(out, false));
	}

	fn settle_to(&mut self, out: &mut impl Output, now: bool) {
		self.notice_taken(out);
		self.look_at(out);
		// Their pointer came to rest while the cursor was still on its way there.
		if !now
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
		if out.taken() {
			self.lent = None;
			self.lifted.append(&mut self.buttons);
		}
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

	/// Takes the cursor to the controller's pointer for a press or wheel; false when this PC's
	/// own hand has it.
	fn borrow(&mut self, out: &mut impl Output, events: &mut Vec<Out>) -> bool {
		let Some(at) = self.at else {
			return true;
		};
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
		let Drag { trail, pinned } = &mut self.drag;
		if !*pinned && let Some(last) = trail.iter().rposition(|(at, _)| at.elapsed() >= ARRIVED) {
			trail.drain(..last);
			*pinned = out.pointer().is_some_and(|(x, y)| {
				!trail
					.iter()
					.any(|(_, (a, b))| (a - x).abs() <= NEAR && (b - y).abs() <= NEAR)
			});
		}
		*pinned
	}

	/// Whether a new press may go to its window; notes the ones that do not get there.
	fn admits(&mut self, out: &mut impl Output, pointer: bool) -> bool {
		match out.target(pointer.then_some(self.at)) {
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
			|| self.admits(out, false)
	}

	/// Presses `button` for the controller at their pointer; false when it may not now. While
	/// this PC's own hand has the mouse the press waits: the viewer's held snapshots bring it
	/// again until it lets go.
	fn press_to(&mut self, out: &mut impl Output, button: MouseButton) -> bool {
		self.look_at(out);
		if self.buttons.contains(&button)
			|| self.lifted.contains(&button)
			|| self.host_first(out)
			|| !self.admits(out, true)
		{
			return false;
		}
		let mut events = Vec::with_capacity(2);
		if self.buttons.is_empty() {
			self.drag = Drag::default();
			// From here on this PC's own motion moves only its own pointer, in a game too.
			let theirs = if self.game {
				self.lend(out, true)
			} else {
				self.borrow(out, &mut events)
			};
			if !theirs {
				return false;
			}
			if let Some(at) = self.at {
				self.drag.trail.push_back((Instant::now(), at));
			}
		}
		self.buttons.push(button);
		events.push(Out::Button { button, down: true });
		out.send(&events);
		true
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
				if !self.buttons.is_empty() {
					if self.hidden.is_some() || self.pinned(out) {
						// The view turns with it, and the pointer stays where the button went down.
						self.drag.trail.clear();
						if moves {
							out.send(&[motion]);
						}
						return;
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
				if self.host_first(out) || !self.admits(out, true) {
					return;
				}
				let mut events = Vec::with_capacity(3);
				// Windows scrolls what is under the cursor.
				let borrowed = self.buttons.is_empty() && !self.game && self.at.is_some();
				if borrowed && !self.borrow(out, &mut events) {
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
				if borrowed {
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
				if self.buttons.contains(&button) {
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
		let holding = !self.buttons.is_empty();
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
			let keep = mouse && buttons.contains(&button);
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
		} else if self.lent.is_some_and(|lent| lent.since.elapsed() >= HOVERS) {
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
use windows_input::{send, start_focused, target};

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
		CURSOR_SHOWING, CURSOR_SUPPRESSED, CURSORINFO, GetClipCursor, GetCursorInfo, GetCursorPos,
		GetForegroundWindow, GetSystemMetrics, GetWindowThreadProcessId, SM_CXVIRTUALSCREEN,
		SM_CYVIRTUALSCREEN, SM_SWAPBUTTON, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WindowFromPoint,
		XBUTTON1, XBUTTON2,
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
			}
		}
	}
	impl Output for Recorder {
		fn send(&mut self, events: &[Out]) {
			self.sent.extend_from_slice(events);
			for event in events {
				if let Out::Absolute { x, y } = *event
					&& let Some(pointer) = &mut self.pointer
				{
					*pointer = (x, y);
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
	}
	impl Recorder {
		fn take(&mut self) -> Vec<Out> {
			std::mem::take(&mut self.sent)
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

	#[test]
	fn a_press_of_this_pcs_own_hand_wins_and_the_controllers_stays_up_until_let_go() {
		let mut out = Recorder {
			pointer: Some(HOME),
			presses: true,
			..Recorder::default()
		};
		let mut injector = Injector::new(SCREEN);
		injector.apply_to(&mut out, to(0.5, 0.5), false, true);
		// This PC's own hand drags something: the controller's press and wheel wait.
		injector.apply_to(&mut out, click(LEFT, true), false, true);
		injector.apply_to(&mut out, Input::Wheel { dx: 0, dy: 120 }, false, true);
		injector.sync_held_to(&mut out, &[], &[LEFT], false, true);
		assert!(out.take().is_empty() && out.held.is_none());
		// It lets go: the button still held comes with the controller's next snapshot.
		out.presses = false;
		let pressed = [
			Out::Absolute { x: -960, y: 540 },
			Out::Button {
				button: LEFT,
				down: true,
			},
		];
		injector.sync_held_to(&mut out, &[], &[LEFT], false, true);
		assert_eq!(out.take(), pressed);
		assert_eq!(out.held, Some((HOME, true)));
		// The controller drags and this PC's own hand presses: the hook lifted the button and
		// brought the cursor home.
		injector.apply_to(&mut out, to(0.25, 0.5), false, true);
		out.take();
		(out.held, out.took, out.presses) = (None, true, true);
		out.pointer = Some(HOME);
		injector.apply_to(&mut out, to(0.3, 0.5), false, true);
		out.presses = false;
		injector.sync_held_to(&mut out, &[], &[LEFT], false, true);
		injector.apply_to(&mut out, click(LEFT, false), false, true);
		assert!(out.take().is_empty());
		// Pressed again, it counts.
		injector.apply_to(&mut out, to(0.5, 0.5), false, true);
		injector.apply_to(&mut out, click(LEFT, true), false, true);
		assert_eq!(out.take(), pressed);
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
