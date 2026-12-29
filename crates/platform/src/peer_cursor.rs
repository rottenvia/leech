//! Two pointers on the host's screen during remote control, in windows no screen capture shows.
//!
//! Windows has one cursor. While this PC's own hand rests, the controller has it, so everything
//! under their pointer answers as it does to a mouse (hover, menus, tooltips, the text cursor),
//! and a stand-in keeps this PC's own pointer in sight where it was. A mouse hook sees this
//! PC's own hand: its first motion, press or wheel step brings the cursor home before it counts.
//! A press wins over whatever the controller holds. While both hands move, the cursor is this
//! PC's, the controller's pointer is drawn in the picture it has on their PC, and it borrows the
//! cursor only for a press, the wheel or a drag, during which this PC's own motion moves the
//! stand-in. What they press while this PC's own hand holds a button waits for it, whole, and
//! shows as a line ([`ink`]) until it is made.
//!
//! In a game it is the same: whoever holds a button turns the view alone, and the other hand
//! moves its own pointer. A hook cannot keep motion from a game that reads the mouse itself, so
//! the opposite motion is sent after it and the two cancel out ([`UNDO_MARK`]).
#![allow(unsafe_code)]

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// Shown this long after the controller's pointer last moved.
const IDLE: Duration = Duration::from_millis(2500);
const FADE_IN: f32 = 0.08;
const FADE_OUT: f32 = 0.3;

/// The arrow in 96-dpi pixels, tip first, clockwise like Windows' own.
const SHAPE: [(f32, f32); 7] = [
	(0.0, 0.0),
	(0.0, 16.0),
	(4.0, 12.4),
	(6.9, 18.9),
	(9.3, 17.9),
	(6.5, 11.5),
	(11.4, 11.5),
];
/// Leech's pink, so it never passes for the host's own cursor.
const FILL: (f32, f32, f32) = (214.0, 51.0, 108.0);

/// Largest side of a pointer picture, in pixels.
pub const MAX_SIDE: u32 = 128;

/// The controller gets the cursor once this PC's own mouse rested this long.
const HAND_RESTS: Duration = Duration::from_millis(350);
/// This many pixels in a row are a hand on the mouse; less is a bumped desk or a restless sensor.
const STIRS: i32 = 4;
/// Motion after a longer pause is a new one.
const IN_A_ROW: u64 = 150;

/// A pointer picture: premultiplied BGRA pixels row by row, and the pixel it points with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shape {
	pub width: u32,
	pub height: u32,
	pub hot: (u32, u32),
	pub pixels: Vec<u32>,
}

impl Shape {
	/// A picture of 1 to [`MAX_SIDE`] pixels a side that points inside itself. No colour stays
	/// brighter than its alpha lets a premultiplied one be.
	pub fn new(width: u32, height: u32, hot: (u32, u32), mut pixels: Vec<u32>) -> Option<Self> {
		let fits = (1..=MAX_SIDE).contains(&width)
			&& (1..=MAX_SIDE).contains(&height)
			&& hot.0 < width
			&& hot.1 < height
			&& pixels.len() == (width * height) as usize;
		if !fits {
			return None;
		}
		for pixel in &mut pixels {
			let alpha = *pixel >> 24;
			let channel = |shift: u32| ((*pixel >> shift) & 255).min(alpha) << shift;
			*pixel = alpha << 24 | channel(16) | channel(8) | channel(0);
		}
		Some(Self {
			width,
			height,
			hot,
			pixels,
		})
	}
}

/// Leech's pink arrow at `scale` times its 96-dpi size.
fn arrow(scale: f32) -> Shape {
	let scale = scale.clamp(1.0, 4.0);
	let pad = (3.0 * scale).ceil();
	let width = (11.4 * scale + 2.0 * pad).ceil() as u32 + 2;
	let height = (18.9 * scale + 2.0 * pad).ceil() as u32 + 2;
	let points: Vec<(f32, f32)> = SHAPE
		.iter()
		.map(|&(x, y)| (x * scale + pad, y * scale + pad))
		.collect();
	let outline = 1.5 * scale;
	let soft = 2.0 * scale;
	let (sx, sy) = (0.8 * scale, 1.4 * scale);
	let mut pixels = Vec::with_capacity((width * height) as usize);
	for y in 0..height {
		for x in 0..width {
			let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
			let shadow = 0.35 * (1.0 - distance(&points, px - sx, py - sy) / soft).clamp(0.0, 1.0);
			let d = distance(&points, px, py);
			let white = (outline + 0.5 - d).clamp(0.0, 1.0);
			let fill = (0.5 - d).clamp(0.0, 1.0);
			// Shadow, then the white rim over it, then the fill over both.
			let mut a = shadow;
			let mut c = (0.0, 0.0, 0.0);
			a = white + a * (1.0 - white);
			c = (
				255.0 * white + c.0 * (1.0 - white),
				255.0 * white + c.1 * (1.0 - white),
				255.0 * white + c.2 * (1.0 - white),
			);
			a = fill + a * (1.0 - fill);
			c = (
				FILL.0 * fill + c.0 * (1.0 - fill),
				FILL.1 * fill + c.1 * (1.0 - fill),
				FILL.2 * fill + c.2 * (1.0 - fill),
			);
			let byte = |v: f32| v.round().clamp(0.0, 255.0) as u32;
			pixels.push((byte(a * 255.0) << 24) | (byte(c.0) << 16) | (byte(c.1) << 8) | byte(c.2));
		}
	}
	let tip = pad as u32;
	Shape {
		width,
		height,
		hot: (tip, tip),
		pixels,
	}
}

/// Distance from a point to the polygon's outline, negative inside it.
fn distance(points: &[(f32, f32)], x: f32, y: f32) -> f32 {
	let mut nearest = f32::MAX;
	let mut inside = false;
	for (i, &(ax, ay)) in points.iter().enumerate() {
		let (bx, by) = points[(i + 1) % points.len()];
		let (ex, ey) = (bx - ax, by - ay);
		let t = (((x - ax) * ex + (y - ay) * ey) / (ex * ex + ey * ey)).clamp(0.0, 1.0);
		let (dx, dy) = (x - ax - ex * t, y - ay - ey * t);
		nearest = nearest.min((dx * dx + dy * dy).sqrt());
		if (ay > y) != (by > y) && x < ax + (y - ay) * ex / ey {
			inside = !inside;
		}
	}
	if inside { -nearest } else { nearest }
}

/// One pixel of a pointer drawn over black and over white, as premultiplied BGRA: what shows
/// through is what it lets through.
fn see_through(black: u32, white: u32) -> u32 {
	let channel = |pixel: u32, shift: u32| (pixel >> shift) & 255;
	let through = [0, 8, 16]
		.into_iter()
		.map(|shift| channel(white, shift) as i32 - channel(black, shift) as i32)
		.max()
		.unwrap_or(0);
	let alpha = (255 - through).clamp(0, 255) as u32;
	let colour = |shift: u32| channel(black, shift).min(alpha) << shift;
	alpha << 24 | colour(16) | colour(8) | colour(0)
}

/// Who has the cursor: [`FREE`], [`HOVER`] or [`PRESS`].
static HOLD: AtomicU8 = AtomicU8::new(FREE);
/// This PC's own hand.
const FREE: u8 = 0;
/// The controller points with it; this PC's own hand takes it back by moving.
const HOVER: u8 = 1;
/// The controller presses or scrolls with it: this PC's own motion moves its stand-in, a press
/// of its own takes the cursor back.
const PRESS: u8 = 2;
/// The cursor arrived at the controller's pointer, which needs no drawing then.
static THERE: AtomicBool = AtomicBool::new(false);
/// This PC's own hand took the cursor back since [`taken`].
static TAKEN: AtomicBool = AtomicBool::new(false);
/// Where this PC's own pointer is meanwhile, x and y packed.
static HOME: AtomicU64 = AtomicU64::new(0);
/// It was in sight when the controller got the cursor, so it stays so. In a game without a
/// pointer there is none to show or to bring home.
static SHOWN: AtomicBool = AtomicBool::new(true);
/// Where the controller's side put the cursor last and the time before, and when.
static PUT: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
static PUT_AT: AtomicU64 = AtomicU64::new(0);
/// Held while the cursor changes hands, so neither side moves it after the other took it.
static CURSOR: Mutex<()> = Mutex::new(());
/// The mouse hook runs. Without it nobody could tell this PC's own hand from the controller's.
static HOOKED: AtomicBool = AtomicBool::new(false);
/// Buttons this PC's own hand holds, as the hook saw them.
static PRESSED: AtomicU8 = AtomicU8::new(0);
/// When this PC's own hand last used its mouse, as [`clock`] milliseconds; 0 never.
static TOUCHED: AtomicU64 = AtomicU64::new(0);
/// Buttons the controller holds, as bits like [`PRESSED`].
static PEER_HELD: AtomicU8 = AtomicU8::new(0);
/// Presses of this PC's own hand, and how often it took the cursor back, since [`own_presses`].
static SEEN: AtomicU32 = AtomicU32::new(0);
static TOOK: AtomicU32 = AtomicU32::new(0);
/// Until when this PC's own hand may go on with what it just did, as [`clock`] milliseconds, and
/// where its last press was.
static BUSY_UNTIL: AtomicU64 = AtomicU64::new(0);
static PRESSED_AT: AtomicU64 = AtomicU64::new(0);
/// Pixels no mouse moves in one step.
const HOP: i32 = 150;
/// How many orders to send input for this PC's own hand Windows does not have yet.
static SENDING: AtomicU32 = AtomicU32::new(0);
/// The controller's stroke may be cut for the wheel of this PC's own hand.
static YIELDS: AtomicBool = AtomicBool::new(false);
/// The strokes to show, and how often they changed.
static INK: Mutex<Vec<Vec<(i32, i32)>>> = Mutex::new(Vec::new());
static INKED: AtomicU32 = AtomicU32::new(0);
/// The pointer window's thread, woken when the cursor changes hands or the stand-in moves.
static DRAWER: AtomicU32 = AtomicU32::new(0);

fn pack((x, y): (i32, i32)) -> u64 {
	(u64::from(x as u32) << 32) | u64::from(y as u32)
}

fn unpack(packed: u64) -> (i32, i32) {
	((packed >> 32) as u32 as i32, packed as u32 as i32)
}

fn cursor() -> MutexGuard<'static, ()> {
	CURSOR.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The controller takes the cursor from `home`, where this PC's own pointer stays (in sight when
/// `shown`), to point with or (`press`) to press, drag or scroll. False when this PC's own hand
/// took it back a moment ago, which the controller's side has to see first, or just pressed.
pub(crate) fn hold(home: (i32, i32), press: bool, shown: bool) -> bool {
	let _cursor = cursor();
	if TAKEN.load(Ordering::Acquire) || press && PRESSED.load(Ordering::Acquire) != 0 {
		return false;
	}
	if HOLD.load(Ordering::Acquire) == FREE {
		// Motion of this PC's own hand may be on its way that Windows worked out from here.
		put(home);
		HOME.store(pack(home), Ordering::Release);
		SHOWN.store(shown, Ordering::Release);
	}
	HOLD.store(if press { PRESS } else { HOVER }, Ordering::Release);
	YIELDS.store(false, Ordering::Release);
	THERE.fetch_or(press, Ordering::AcqRel);
	wake_drawer();
	true
}

/// The controller gives the cursor back: where this PC's own pointer went meanwhile.
pub(crate) fn release() -> (i32, i32) {
	let _cursor = cursor();
	if HOLD.swap(FREE, Ordering::AcqRel) != FREE {
		THERE.store(false, Ordering::Release);
		wake_drawer();
	}
	unpack(HOME.load(Ordering::Acquire))
}

/// Points with the cursor at `at`; false when this PC's own hand has it.
pub(crate) fn point(at: (i32, i32)) -> bool {
	let _cursor = cursor();
	let theirs = HOLD.load(Ordering::Acquire) != FREE;
	if theirs {
		put(at);
		set_cursor(at);
		if !THERE.swap(true, Ordering::AcqRel) {
			wake_drawer();
		}
	}
	theirs
}

/// Notes where the controller's side puts the cursor.
fn put(at: (i32, i32)) {
	let before = PUT[0].swap(pack(at), Ordering::AcqRel);
	PUT[1].store(before, Ordering::Release);
	PUT_AT.store(clock(), Ordering::Release);
}

/// This PC's own hand holds no button and is not about to go on with a second click or the wheel.
pub(crate) fn hand_done() -> bool {
	!host_presses() && clock() >= BUSY_UNTIL.load(Ordering::Acquire)
}

/// The cursor makes a stroke of the controller that waited: their pointer is somewhere else by
/// now and needs drawing. When it `yields`, the wheel of this PC's own hand cuts it.
pub(crate) fn beside(yields: bool) {
	YIELDS.store(yields, Ordering::Release);
	THERE.store(false, Ordering::Release);
	wake_drawer();
}

/// Shows these ways on the screen, and in the picture the controller gets: strokes of theirs
/// that wait for this PC's own hand.
pub(crate) fn ink(ways: Vec<Vec<(i32, i32)>>) {
	*INK.lock().unwrap_or_else(PoisonError::into_inner) = ways;
	INKED.fetch_add(1, Ordering::AcqRel);
	wake_drawer();
}

/// Lays `colour` over the pixels within `radius` of the line from `from` to `to`, soft at the
/// rim. `pixels` are premultiplied ARGB, `width` to a row.
fn line(
	pixels: &mut [u32],
	width: i32,
	(from, to): ((i32, i32), (i32, i32)),
	radius: f32,
	colour: (f32, f32, f32),
) {
	let height = pixels.len() as i32 / width.max(1);
	let (x0, y0) = (from.0 as f32, from.1 as f32);
	let (dx, dy) = (to.0 as f32 - x0, to.1 as f32 - y0);
	let long = (dx * dx + dy * dy).max(1.0);
	// Along the longer axis, a few pixels to both sides of the line.
	let steep = dy.abs() > dx.abs();
	let (start, run, side, drift) = if steep {
		(y0, dy, x0, dx)
	} else {
		(x0, dx, y0, dy)
	};
	let (near, far) = (start.min(start + run), start.max(start + run));
	let around = (radius * 1.5 + 2.0) as i32;
	for along in (near - radius - 1.0) as i32..=(far + radius + 1.0) as i32 {
		let share = if run == 0.0 {
			0.0
		} else {
			((along as f32 - start) / run).clamp(0.0, 1.0)
		};
		let middle = (side + share * drift).round() as i32;
		for across in middle - around..=middle + around {
			let (x, y) = if steep {
				(across, along)
			} else {
				(along, across)
			};
			if x < 0 || y < 0 || x >= width || y >= height {
				continue;
			}
			let (a, b) = (x as f32 - x0, y as f32 - y0);
			let share = ((a * dx + b * dy) / long).clamp(0.0, 1.0);
			let cover = radius + 0.5 - (a - share * dx).hypot(b - share * dy);
			if cover > 0.0 {
				let pixel = &mut pixels[(y * width + x) as usize];
				*pixel = over(*pixel, colour, cover.min(1.0));
			}
		}
	}
}

/// `colour` this opaque on top of a premultiplied pixel.
fn over(under: u32, (red, green, blue): (f32, f32, f32), alpha: f32) -> u32 {
	let mix = |shift: u32, top: f32| {
		let under = (under >> shift & 0xFF) as f32;
		((top * alpha + under * (1.0 - alpha)).round() as u32) << shift
	};
	mix(24, 255.0) | mix(16, red) | mix(8, green) | mix(0, blue)
}

/// How far this PC's own hand moved the cursor to `to`, which is at `now`. Windows works `to` out
/// from where the cursor was, and it may have been moved since, to the controller's place or home:
/// then `to` is far from `now` and near one of the places before.
fn moved_by(to: (i32, i32), now: (i32, i32)) -> (i32, i32) {
	let from = |(x, y): (i32, i32)| (to.0.saturating_sub(x), to.1.saturating_sub(y));
	let far = |(dx, dy): (i32, i32)| dx.saturating_abs().saturating_add(dy.saturating_abs());
	let recent = SENDING.load(Ordering::Acquire) != 0
		|| clock().saturating_sub(PUT_AT.load(Ordering::Acquire)) <= 3;
	PUT.iter()
		// A busy PC may take longer, but no hand gets this far at once.
		.filter(|_| recent || far(from(now)) > HOP)
		.map(|put| from(unpack(put.load(Ordering::Acquire))))
		.chain([from(now)])
		.min_by_key(|&way| far(way))
		.unwrap_or_default()
}

/// This PC's own hand took the cursor back since the controller last got it. Waits the moment until
/// the cursor is home and that hand's press sent: before that the controller's side would take the
/// place it is still at for this PC's own, or the way home for a game that holds the pointer.
pub(crate) fn taken() -> bool {
	let took = {
		let _cursor = cursor();
		TAKEN.load(Ordering::Acquire)
	};
	let since = Instant::now();
	while took && SENDING.load(Ordering::Acquire) != 0 {
		if since.elapsed() > Duration::from_millis(50) {
			return false;
		}
		std::thread::yield_now();
	}
	took && TAKEN.swap(false, Ordering::AcqRel)
}

fn holding() -> bool {
	HOLD.load(Ordering::Acquire) != FREE
}

/// The controller has the cursor, and this PC's own pointer shows as a stand-in.
pub fn apart() -> bool {
	holding()
}

/// This PC's own pointer: where its stand-in is while the controller has the cursor, or while the
/// cursor is on its way back.
pub fn own_place() -> Option<(i32, i32)> {
	if holding() || SENDING.load(Ordering::Acquire) != 0 {
		SHOWN
			.load(Ordering::Acquire)
			.then(|| unpack(HOME.load(Ordering::Acquire)))
	} else {
		crate::remote_input::cursor_place()
	}
}

/// What the cursor looks like where the controller points: a [`LOOKS`] index, 0 (the arrow)
/// while this PC's own hand has it.
pub fn look() -> u8 {
	if holding() { cursor_look() } else { 0 }
}

/// Windows' own pointers, by the number that travels for them. The arrow stands for any other.
pub const LOOKS: [Look; 13] = [
	Look::Arrow,
	Look::Text,
	Look::Hand,
	Look::Vertical,
	Look::Horizontal,
	Look::Falling,
	Look::Rising,
	Look::All,
	Look::Wait,
	Look::Progress,
	Look::No,
	Look::Cross,
	Look::Help,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Look {
	Arrow,
	Text,
	Hand,
	/// Resizes up and down, left and right, along the falling and the rising diagonal.
	Vertical,
	Horizontal,
	Falling,
	Rising,
	/// Moves something in any direction.
	All,
	Wait,
	Progress,
	No,
	Cross,
	Help,
}

/// Milliseconds since this module first looked, from 1.
pub(crate) fn clock() -> u64 {
	static START: OnceLock<Instant> = OnceLock::new();
	START.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
}

/// How long since `when`, a [`clock`] reading.
fn since(when: &AtomicU64) -> Duration {
	match when.load(Ordering::Acquire) {
		0 => Duration::MAX,
		at => Duration::from_millis(clock().saturating_sub(at)),
	}
}

/// This PC's own hand leaves its mouse alone, as far as the hook sees it.
pub fn hand_rests() -> bool {
	HOOKED.load(Ordering::Acquire) && !host_presses() && since(&TOUCHED) >= HAND_RESTS
}

/// This PC's own hand holds a button or moves its mouse. Without the hook nothing says so.
pub(crate) fn hand_plays() -> bool {
	host_presses() || since(&TOUCHED) < HAND_RESTS
}

/// This PC's own hand moved the cursor where the hook does not see it.
pub(crate) fn hand_moved() {
	TOUCHED.store(clock(), Ordering::Release);
}

/// The controller's button `bit` just went down or up.
pub(crate) fn peer_button(bit: u8, down: bool) {
	if down {
		PEER_HELD.fetch_or(bit, Ordering::AcqRel);
	} else {
		PEER_HELD.fetch_and(!bit, Ordering::AcqRel);
	}
}

/// Since the last call: presses of this PC's own hand, and how often it took the cursor back
/// from the controller.
pub fn own_presses() -> (u32, u32) {
	(
		SEEN.swap(0, Ordering::AcqRel),
		TOOK.swap(0, Ordering::AcqRel),
	)
}

#[cfg(target_os = "windows")]
pub use windows_cursor::{PeerCursor, own_pointer};
#[cfg(target_os = "windows")]
pub(crate) use windows_cursor::{cursor_draws, frame, host_presses};
#[cfg(target_os = "windows")]
use windows_cursor::{cursor_look, set_cursor, wake_drawer};

#[cfg(target_os = "windows")]
mod windows_cursor {
	use super::{
		BUSY_UNTIL, DRAWER, FADE_IN, FADE_OUT, FILL, FREE, HOLD, HOME, HOOKED, HOVER, IDLE,
		IN_A_ROW, INK, INKED, MAX_SIDE, PEER_HELD, PRESS, PRESSED, PRESSED_AT, SEEN, SENDING,
		SHOWN, STIRS, Shape, TAKEN, THERE, TOOK, TOUCHED, YIELDS, arrow, clock, holding, line,
		moved_by, pack, put, see_through, unpack,
	};
	use crate::raw_mouse::{MouseEvent, RawMouse};
	use crate::remote_input::{CLICK, INJECTED_MARK, REPLAY_MARK, UNDO_MARK};
	use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
	use std::sync::{Mutex, MutexGuard, PoisonError, mpsc};
	use std::thread::JoinHandle;
	use std::time::{Duration, Instant};
	use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
	use windows::Win32::Graphics::Gdi::{
		AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
		CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush,
		GetDC, GetDeviceCaps, GetObjectW, HBITMAP, HDC, HGDIOBJ, LOGPIXELSX, ReleaseDC,
		SelectObject, VREFRESH,
	};
	use windows::Win32::System::LibraryLoader::GetModuleHandleW;
	use windows::Win32::System::Threading::{
		GetCurrentThread, GetCurrentThreadId, INFINITE, SetThreadPriority,
		THREAD_PRIORITY_TIME_CRITICAL,
	};
	use windows::Win32::UI::Input::KeyboardAndMouse::{
		GetAsyncKeyState, GetDoubleClickTime, INPUT, INPUT_0, INPUT_MOUSE, MOUSE_EVENT_FLAGS,
		MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
		MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
		MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VK_LBUTTON,
		VK_MBUTTON, VK_RBUTTON, VK_XBUTTON1, VK_XBUTTON2,
	};
	use windows::Win32::UI::WindowsAndMessaging::{
		CURSORINFO, CallNextHookEx, CreateWindowExW, DI_NORMAL, DestroyWindow, DispatchMessageW,
		DrawIconEx, GetCursorInfo, GetCursorPos, GetIconInfo, GetMessageW, GetSystemMetrics,
		HC_ACTION, HICON, HWND_TOPMOST, ICONINFO, IDC_APPSTARTING, IDC_ARROW, IDC_CROSS, IDC_HAND,
		IDC_HELP, IDC_IBEAM, IDC_NO, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE,
		IDC_SIZEWE, IDC_WAIT, LoadCursorW, MSG, MSLLHOOKSTRUCT, MWMO_INPUTAVAILABLE,
		MsgWaitForMultipleObjectsEx, PM_NOREMOVE, PM_REMOVE, PeekMessageW, PostThreadMessageW,
		QS_ALLINPUT, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN,
		SM_SWAPBUTTON, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_HIDE, SW_SHOWNOACTIVATE,
		SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetCursorPos, SetWindowDisplayAffinity,
		SetWindowPos, SetWindowsHookExW, ShowWindow, ULW_ALPHA, UnhookWindowsHookEx,
		UpdateLayeredWindow, WDA_EXCLUDEFROMCAPTURE, WH_MOUSE_LL, WM_APP, WM_LBUTTONDOWN,
		WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL,
		WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_XBUTTONDOWN, WM_XBUTTONUP, WS_EX_LAYERED,
		WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP, XBUTTON1,
		XBUTTON2,
	};
	use windows::core::{PCWSTR, w};

	const PLACE: u32 = WM_APP;
	const HIDE: u32 = WM_APP + 1;
	/// A new picture of the controller's pointer waits in the channel.
	const RESHAPE: u32 = WM_APP + 2;
	/// The cursor changed hands, or this PC's own pointer moved meanwhile.
	const HELD: u32 = WM_APP + 3;
	/// Animation steps while it shows or fades.
	const FRAME: Duration = Duration::from_millis(16);
	/// Milliseconds until Windows and every hook saw a button go up, and between two steps of a
	/// wheel that turns.
	const DROPS: u64 = 25;
	const SCROLLS: u64 = 200;
	/// Back above windows that came to the front at most this often while it moves.
	const TOP_EVERY: Duration = Duration::from_millis(500);

	/// The pointer's window, the mouse hook and their threads; dropping it takes both away.
	pub struct PeerCursor {
		pub(super) thread_id: u32,
		thread: Option<JoinHandle<()>>,
		hook: Option<(u32, JoinHandle<()>)>,
		/// Sends what the hook must not send itself; ends with the hook.
		replays: Option<JoinHandle<()>>,
		/// Takes back what a game reads of this PC's own hand while the controller plays.
		undo: Option<RawMouse>,
		shapes: mpsc::Sender<Shape>,
		last: Option<(i32, i32)>,
	}

	impl PeerCursor {
		pub fn start() -> Option<Self> {
			// Whatever an earlier session left.
			super::release();
			super::taken();
			super::ink(Vec::new());
			let (ready, started) = mpsc::sync_channel(1);
			let (shapes, pictures) = mpsc::channel();
			let thread = std::thread::Builder::new()
				.name("peer-cursor".to_owned())
				.spawn(move || run(&ready, &pictures))
				.ok()?;
			let thread_id = match started.recv() {
				Ok(Some(thread_id)) => thread_id,
				_ => {
					let _ = thread.join();
					return None;
				}
			};
			DRAWER.store(thread_id, Ordering::Release);
			let (orders, replays) = mpsc::channel();
			let replays = std::thread::Builder::new()
				.name("host-replay".to_owned())
				.spawn(move || replayer(&replays))
				.ok();
			*orders_to() = replays.is_some().then_some(orders);
			// Without the hook the controller only borrows the cursor to press and scroll.
			let (ready, started) = mpsc::sync_channel(1);
			let hook = std::thread::Builder::new()
				.name("host-mouse".to_owned())
				.spawn(move || hook(&ready))
				.ok()
				.and_then(|hook| match started.recv() {
					Ok(Some(id)) => Some((id, hook)),
					_ => {
						let _ = hook.join();
						None
					}
				});
			// Only what the hook holds back.
			let undo = hook
				.is_some()
				.then(|| RawMouse::start_at_once(undo).ok())
				.flatten();
			Some(Self {
				thread_id,
				thread: Some(thread),
				hook,
				replays,
				undo,
				shapes,
				last: None,
			})
		}

		/// Puts the tip on this virtual-desktop pixel; `None` takes it away at once.
		pub fn place(&mut self, at: Option<(i32, i32)>) {
			if at == self.last {
				return;
			}
			self.last = at;
			match at {
				Some((x, y)) => self.post(PLACE, x, y),
				None => self.post(HIDE, 0, 0),
			}
		}

		/// Draws the controller's pointer with their own picture from now on.
		pub fn reshape(&mut self, shape: Shape) {
			if self.shapes.send(shape).is_ok() {
				self.post(RESHAPE, 0, 0);
			}
		}

		fn post(&self, message: u32, x: i32, y: i32) {
			// SAFETY: posts plain integers to the thread this PeerCursor owns.
			let _ = unsafe {
				PostThreadMessageW(
					self.thread_id,
					message,
					WPARAM(x as isize as usize),
					LPARAM(y as isize),
				)
			};
		}
	}

	impl Drop for PeerCursor {
		fn drop(&mut self) {
			// Nothing is taken back that nothing holds back.
			self.undo = None;
			// The hook first: this PC's mouse is never held back without it.
			if let Some((id, hook)) = self.hook.take() {
				// SAFETY: as in post.
				let _ = unsafe { PostThreadMessageW(id, WM_QUIT, WPARAM(0), LPARAM(0)) };
				let _ = hook.join();
			}
			*orders_to() = None;
			if let Some(replays) = self.replays.take() {
				let _ = replays.join();
			}
			DRAWER.store(0, Ordering::Release);
			// SAFETY: as in post.
			let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
			if let Some(thread) = self.thread.take() {
				let _ = thread.join();
			}
		}
	}

	/// Moves the cursor without going through the input queue: no hook sees it, and a program
	/// running as administrator in front does not stop it.
	pub(super) fn set_cursor(at: (i32, i32)) {
		// SAFETY: plain values; fails on the secure desktop.
		let _ = unsafe { SetCursorPos(at.0, at.1) };
	}

	pub(super) fn wake_drawer() {
		// SAFETY: posts plain integers; a thread that is gone just fails it.
		let _ = unsafe {
			PostThreadMessageW(DRAWER.load(Ordering::Acquire), HELD, WPARAM(0), LPARAM(0))
		};
	}

	/// The [`super::LOOKS`] index of the cursor on screen now.
	pub(super) fn cursor_look() -> u8 {
		cursor_index().flatten().unwrap_or(0)
	}

	/// The cursor on screen is a picture of the program's own or the cross, as over a canvas.
	pub(crate) fn cursor_draws() -> bool {
		cursor_index().is_some_and(|index| {
			index.is_none_or(|index| super::LOOKS[usize::from(index)] == super::Look::Cross)
		})
	}

	/// How long the screen shows one picture.
	pub(crate) fn frame() -> Duration {
		// SAFETY: a screen DC, released at once.
		let rate = unsafe {
			let screen = GetDC(None);
			let rate = GetDeviceCaps(Some(screen), VREFRESH);
			ReleaseDC(None, screen);
			rate
		};
		// 0 and 1 stand for the hardware's own rate.
		Duration::from_secs(1)
			/ if rate > 1 {
				rate.clamp(30, 240) as u32
			} else {
				60
			}
	}

	/// The cursor on screen now: its [`super::LOOKS`] index, or none of those.
	fn cursor_index() -> Option<Option<u8>> {
		let mut info = CURSORINFO {
			cbSize: size_of::<CURSORINFO>() as u32,
			..Default::default()
		};
		// SAFETY: a stack struct with its size set; the shared system cursors are never freed.
		unsafe {
			if GetCursorInfo(&mut info).is_err() || info.hCursor.is_invalid() {
				return None;
			}
			let index = [
				IDC_ARROW,
				IDC_IBEAM,
				IDC_HAND,
				IDC_SIZENS,
				IDC_SIZEWE,
				IDC_SIZENWSE,
				IDC_SIZENESW,
				IDC_SIZEALL,
				IDC_WAIT,
				IDC_APPSTARTING,
				IDC_NO,
				IDC_CROSS,
				IDC_HELP,
			]
			.into_iter()
			.position(|system| {
				LoadCursorW(None, system).is_ok_and(|system| system == info.hCursor)
			});
			Some(index.map(|index| index as u8))
		}
	}

	/// This PC's own hand holds a mouse button.
	pub(crate) fn host_presses() -> bool {
		let pressed = PRESSED.load(Ordering::Acquire);
		if pressed == 0 {
			return false;
		}
		// Windows does not know of the press yet.
		if SENDING.load(Ordering::Acquire) != 0 {
			return true;
		}
		// A release the hook missed (a program running as administrator in front) shows here.
		let down = [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2]
			.into_iter()
			// SAFETY: plain query.
			.any(|key| unsafe { GetAsyncKeyState(i32::from(key.0)) } < 0);
		if !down {
			PRESSED.store(0, Ordering::Release);
		}
		down
	}

	/// The low-level mouse hook on its own thread for the whole session: every move of this
	/// PC's mouse waits for it, so it does nothing else, ahead of everything.
	fn hook(ready: &mpsc::SyncSender<Option<u32>>) {
		// SAFETY: thread-local calls on this thread, a stack MSG, and a hook procedure that
		// lives for the whole program.
		let hook = unsafe {
			let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
			let mut message = MSG::default();
			let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
			let module = GetModuleHandleW(PCWSTR::null()).ok().map(Into::into);
			SetWindowsHookExW(WH_MOUSE_LL, Some(procedure), module, 0)
		};
		let Ok(hook) = hook else {
			let _ = ready.send(None);
			return;
		};
		HOOKED.store(true, Ordering::Release);
		// SAFETY: plain query of the calling thread.
		let _ = ready.send(Some(unsafe { GetCurrentThreadId() }));
		let mut message = MSG::default();
		// SAFETY: this thread's own queue; hook calls arrive inside GetMessageW.
		while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {}
		HOOKED.store(false, Ordering::Release);
		// SAFETY: the hook this thread installed above.
		let _ = unsafe { UnhookWindowsHookEx(hook) };
		PRESSED.store(0, Ordering::Release);
	}

	unsafe extern "system" fn procedure(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
		if code == HC_ACTION as i32 {
			// SAFETY: for HC_ACTION, lparam points to an MSLLHOOKSTRUCT valid for this call.
			let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
			// Everything but Leech's own input, which carries its marks, is this PC's own hand:
			// also when mouse software replays it and Windows calls it injected.
			match info.dwExtraInfo {
				// For the games that read the mouse themselves; the cursor never moved.
				UNDO_MARK => return LRESULT(1),
				INJECTED_MARK if late(wparam.0 as u32, info) => return LRESULT(1),
				INJECTED_MARK if wparam.0 as u32 == WM_MOUSEMOVE => put((info.pt.x, info.pt.y)),
				INJECTED_MARK | REPLAY_MARK => {}
				_ if own(wparam.0 as u32, info) => return LRESULT(1),
				_ => {}
			}
		}
		// SAFETY: forwards this call's own arguments down the hook chain.
		unsafe { CallNextHookEx(None, code, wparam, lparam) }
	}

	/// Whether motion this long, on top of what came just before, is a hand on the mouse.
	fn stirs((dx, dy): (i32, i32)) -> bool {
		static WAY: AtomicI32 = AtomicI32::new(0);
		static LAST: AtomicU64 = AtomicU64::new(0);
		let now = clock();
		let way = if now.saturating_sub(LAST.swap(now, Ordering::Relaxed)) > IN_A_ROW {
			0
		} else {
			WAY.load(Ordering::Relaxed)
		};
		let way = way.saturating_add(dx.saturating_abs().saturating_add(dy.saturating_abs()));
		WAY.store(way, Ordering::Relaxed);
		way >= STIRS
	}

	/// The opposite of what this PC's own hand just did, while the controller has the mouse: the
	/// hook keeps its motion from the cursor, but not from a game that reads the mouse itself.
	fn undo(events: &[MouseEvent]) {
		if HOLD.load(Ordering::Acquire) != PRESS {
			return;
		}
		let back: Vec<INPUT> = events
			.iter()
			.filter_map(|event| match *event {
				MouseEvent::Motion { dx, dy } if dx != 0 || dy != 0 => {
					let mut back = mouse(0, MOUSEEVENTF_MOVE, UNDO_MARK);
					back.Anonymous.mi.dx = dx.saturating_neg();
					back.Anonymous.mi.dy = dy.saturating_neg();
					Some(back)
				}
				MouseEvent::Wheel { dx, dy } if dx != 0 || dy != 0 => {
					let (step, flags) = if dy != 0 {
						(dy, MOUSEEVENTF_WHEEL)
					} else {
						(dx, MOUSEEVENTF_HWHEEL)
					};
					Some(mouse(step.saturating_neg() as u32, flags, UNDO_MARK))
				}
				_ => None,
			})
			.collect();
		replay(&back);
	}

	/// The controller's motion or press was on its way when this PC's own hand pressed or took the
	/// cursor back. It would land in the middle of what that hand does, and nobody would lift the
	/// button; or their release, which would lift the button that hand holds.
	fn late(message: u32, info: &MSLLHOOKSTRUCT) -> bool {
		let down = matches!(
			message,
			WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
		);
		let pressed = PRESSED.load(Ordering::Acquire);
		let late = HOLD.load(Ordering::Acquire) == FREE
			&& if down || message == WM_MOUSEMOVE {
				pressed != 0 || TAKEN.load(Ordering::Acquire)
			} else {
				pressed & button_of(message, info) != 0
			};
		if late && down {
			PEER_HELD.fetch_and(!button_of(message, info), Ordering::AcqRel);
		}
		late
	}

	/// The bit of the button this message is about.
	fn button_of(message: u32, info: &MSLLHOOKSTRUCT) -> u8 {
		match message {
			WM_LBUTTONDOWN | WM_LBUTTONUP => 1,
			WM_RBUTTONDOWN | WM_RBUTTONUP => 2,
			WM_MBUTTONDOWN | WM_MBUTTONUP => 4,
			WM_XBUTTONDOWN | WM_XBUTTONUP if (info.mouseData >> 16) as u16 == XBUTTON1 => 8,
			WM_XBUTTONDOWN | WM_XBUTTONUP => 16,
			_ => 0,
		}
	}

	/// How long after this PC's own hand let go at `at` the controller's strokes still wait: a
	/// second click may follow a click, and Windows has yet to drop what was dragged.
	fn pause_after(at: (i32, i32)) -> u64 {
		let (x, y) = unpack(PRESSED_AT.load(Ordering::Acquire));
		if (at.0 - x).abs().max((at.1 - y).abs()) <= CLICK {
			// SAFETY: reads a system value.
			u64::from(unsafe { GetDoubleClickTime() })
		} else {
			DROPS
		}
	}

	/// Notes this PC's own hand and brings the cursor home for it; true to hold the event back.
	fn own(message: u32, info: &MSLLHOOKSTRUCT) -> bool {
		let hold = HOLD.load(Ordering::Acquire);
		if message != WM_MOUSEMOVE {
			// Also what is held back below: the hand that scrolls is not at rest.
			TOUCHED.store(clock(), Ordering::Release);
		}
		let button = button_of(message, info);
		match message {
			WM_MOUSEMOVE => {
				let mut at = POINT::default();
				// SAFETY: writes the one point it is given: where the cursor is before this move.
				let moved = if unsafe { GetCursorPos(&mut at) }.is_ok() {
					moved_by((info.pt.x, info.pt.y), (at.x, at.y))
				} else {
					(0, 0)
				};
				let stirs = stirs(moved);
				if stirs {
					TOUCHED.store(clock(), Ordering::Release);
				}
				// On its way home the cursor is still where the controller had it, and Windows worked
				// this motion out from there: let through, it would take the press along.
				if hold == FREE && SENDING.load(Ordering::Acquire) == 0 {
					return false;
				}
				let _ = HOME.fetch_update(Ordering::AcqRel, Ordering::Acquire, |home| {
					let (x, y) = unpack(home);
					let (x, y) = (x.saturating_add(moved.0), y.saturating_add(moved.1));
					Some(pack(on_desk(x, y)))
				});
				if hold == HOVER && stirs {
					take_back(None);
				} else {
					wake_drawer();
				}
				true
			}
			WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN => {
				crate::power_guard::pressed(false);
				// Together with who has the cursor, so the controller's press sees this one or
				// this one sees theirs.
				let hold = {
					let _cursor = super::cursor();
					if PRESSED.fetch_or(button, Ordering::AcqRel) & button == 0 {
						SEEN.fetch_add(1, Ordering::Relaxed);
					}
					HOLD.load(Ordering::Acquire)
				};
				PRESSED_AT.store(
					if hold == FREE {
						pack((info.pt.x, info.pt.y))
					} else {
						HOME.load(Ordering::Acquire)
					},
					Ordering::Release,
				);
				if hold == FREE {
					return follows(press(button, true, REPLAY_MARK));
				}
				// The press belongs where this PC's own pointer is.
				take_back(Some(press(button, true, REPLAY_MARK)));
				true
			}
			WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP | WM_XBUTTONUP => {
				// Before the button counts as up: that is what a waiting stroke looks for.
				let pause = pause_after((info.pt.x, info.pt.y));
				BUSY_UNTIL.store(clock() + pause, Ordering::Release);
				PRESSED.fetch_and(!button, Ordering::AcqRel);
				follows(press(button, false, REPLAY_MARK))
			}
			WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
				BUSY_UNTIL.fetch_max(clock() + SCROLLS, Ordering::AcqRel);
				let flags = if message == WM_MOUSEWHEEL {
					MOUSEEVENTF_WHEEL
				} else {
					MOUSEEVENTF_HWHEEL
				};
				let delta = i32::from((info.mouseData >> 16) as i16);
				let step = mouse(delta as u32, flags, REPLAY_MARK);
				if hold == FREE {
					return follows(step);
				}
				if hold == HOVER || YIELDS.load(Ordering::Acquire) {
					take_back(Some(step));
				}
				true
			}
			_ => false,
		}
	}

	/// This PC's own hand gets the cursor, at its own pointer, and does `then` there. What the
	/// controller holds goes up first, where it is.
	fn take_back(then: Option<INPUT>) {
		let _cursor = super::cursor();
		let held = if HOLD.swap(FREE, Ordering::AcqRel) == PRESS {
			PEER_HELD.swap(0, Ordering::AcqRel)
		} else {
			0
		};
		TAKEN.store(true, Ordering::Release);
		THERE.store(false, Ordering::Release);
		TOOK.fetch_add(1, Ordering::Relaxed);
		let order = Replay {
			ups: [1, 2, 4, 8, 16]
				.into_iter()
				.filter(|bit| held & bit != 0)
				.map(|bit| press(bit, false, REPLAY_MARK))
				.collect(),
			home: SHOWN.load(Ordering::Acquire),
			then,
		};
		if order.ups.is_empty() && order.then.is_none() {
			order.run();
		} else {
			hand_over(order);
		}
	}

	/// Whether `input` of this PC's own hand has to wait for what is still being sent for it: a
	/// quick click would otherwise let go before its press arrives, and the button stay down.
	fn follows(input: INPUT) -> bool {
		let waits = SENDING.load(Ordering::Acquire) != 0;
		if waits {
			hand_over(Replay {
				ups: Vec::new(),
				home: false,
				then: Some(input),
			});
		}
		waits
	}

	fn hand_over(order: Replay) {
		let order = match &*orders_to() {
			Some(orders) => {
				SENDING.fetch_add(1, Ordering::AcqRel);
				match orders.send(order) {
					Ok(()) => return,
					Err(back) => {
						SENDING.fetch_sub(1, Ordering::AcqRel);
						back.0
					}
				}
			}
			None => order,
		};
		order.run();
	}

	/// What follows when this PC's own hand takes the cursor back.
	struct Replay {
		ups: Vec<INPUT>,
		home: bool,
		then: Option<INPUT>,
	}
	impl Replay {
		fn run(&self) {
			replay(&self.ups);
			if self.home {
				set_cursor(unpack(HOME.load(Ordering::Acquire)));
			}
			replay(self.then.as_slice());
			wake_drawer();
		}
	}

	/// To the thread that sends for the hook. Input sent inside a hook waits for input another
	/// thread is sending, and that one waits for the hook: Windows then held up every mouse for
	/// 300 to 600 ms, right when this PC's own hand pressed in the middle of the controller's drag.
	static ORDERS: Mutex<Option<mpsc::Sender<Replay>>> = Mutex::new(None);

	fn orders_to() -> MutexGuard<'static, Option<mpsc::Sender<Replay>>> {
		ORDERS.lock().unwrap_or_else(PoisonError::into_inner)
	}

	fn replayer(orders: &mpsc::Receiver<Replay>) {
		// SAFETY: the calling thread.
		let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) };
		for order in orders {
			order.run();
			SENDING.fetch_sub(1, Ordering::AcqRel);
		}
	}

	/// This PC's own hand clicks in the middle of the controller's drag, faster than its press is
	/// sent on. Nothing is really sent: the test takes the orders.
	#[cfg(test)]
	#[test]
	fn a_quick_click_never_lets_go_before_its_press() {
		let flags = |order: &Replay| {
			let inputs = order.ups.iter().chain(&order.then);
			// SAFETY: every input here is a mouse input.
			inputs
				.map(|input| unsafe { input.Anonymous.mi.dwFlags })
				.collect::<Vec<_>>()
		};
		let _alone = super::ALONE.lock().unwrap_or_else(PoisonError::into_inner);
		let (orders, taken) = mpsc::channel();
		*orders_to() = Some(orders);
		HOLD.store(PRESS, Ordering::Release);
		PEER_HELD.store(4, Ordering::Release);
		let info = MSLLHOOKSTRUCT::default();
		assert!(own(WM_LBUTTONDOWN, &info) && host_presses());
		// Until it is sent, motion does not reach the cursor, the controller's side does not see
		// it, and nothing of theirs that was on its way gets through.
		assert!(own(WM_MOUSEMOVE, &info) && !super::taken());
		for message in [WM_MOUSEMOVE, WM_LBUTTONUP, WM_RBUTTONDOWN] {
			assert!(late(message, &info));
		}
		assert!(!late(WM_RBUTTONUP, &info));
		assert!(own(WM_LBUTTONUP, &info) && !host_presses());
		let (first, second) = (taken.recv().unwrap(), taken.recv().unwrap());
		let left = |down| {
			// SAFETY: a mouse input.
			unsafe { press(1, down, REPLAY_MARK).Anonymous.mi.dwFlags }
		};
		assert_eq!(flags(&first), [MOUSEEVENTF_MIDDLEUP, left(true)]);
		assert_eq!(flags(&second), [left(false)]);
		// Once Windows has them, a click goes its own way again.
		SENDING.store(0, Ordering::Release);
		assert!(super::taken() && !own(WM_MOUSEMOVE, &info));
		assert!(!own(WM_LBUTTONDOWN, &info) && !own(WM_LBUTTONUP, &info));
		assert!(taken.try_recv().is_err());
		*orders_to() = None;
	}

	fn mouse(data: u32, flags: MOUSE_EVENT_FLAGS, mark: usize) -> INPUT {
		INPUT {
			r#type: INPUT_MOUSE,
			Anonymous: INPUT_0 {
				mi: MOUSEINPUT {
					mouseData: data,
					dwFlags: flags,
					dwExtraInfo: mark,
					..Default::default()
				},
			},
		}
	}

	/// Button `bit` as windows see it going down or up.
	fn press(bit: u8, down: bool, mark: usize) -> INPUT {
		// SAFETY: reads a system value. SendInput presses physical buttons; the hook and the
		// controller mean primary and secondary.
		let swapped = unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0;
		let bit = match bit {
			1 if swapped => 2,
			2 if swapped => 1,
			bit => bit,
		};
		let (data, flags) = match (bit, down) {
			(1, true) => (0, MOUSEEVENTF_LEFTDOWN),
			(1, false) => (0, MOUSEEVENTF_LEFTUP),
			(2, true) => (0, MOUSEEVENTF_RIGHTDOWN),
			(2, false) => (0, MOUSEEVENTF_RIGHTUP),
			(4, true) => (0, MOUSEEVENTF_MIDDLEDOWN),
			(4, false) => (0, MOUSEEVENTF_MIDDLEUP),
			(8, true) => (XBUTTON1, MOUSEEVENTF_XDOWN),
			(8, false) => (XBUTTON1, MOUSEEVENTF_XUP),
			(_, true) => (XBUTTON2, MOUSEEVENTF_XDOWN),
			(_, false) => (XBUTTON2, MOUSEEVENTF_XUP),
		};
		mouse(u32::from(data), flags, mark)
	}

	fn replay(inputs: &[INPUT]) {
		if !inputs.is_empty() {
			// SAFETY: initialized mouse INPUTs with the documented element size.
			unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
		}
	}

	/// The nearest pixel of the virtual desktop.
	fn on_desk(x: i32, y: i32) -> (i32, i32) {
		// SAFETY: GetSystemMetrics only reads system values.
		let (left, top, width, height) = unsafe {
			(
				GetSystemMetrics(SM_XVIRTUALSCREEN),
				GetSystemMetrics(SM_YVIRTUALSCREEN),
				GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
				GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
			)
		};
		(
			x.clamp(left, left + width - 1),
			y.clamp(top, top + height - 1),
		)
	}

	fn bitmap_info(width: i32, height: i32) -> BITMAPINFO {
		BITMAPINFO {
			bmiHeader: BITMAPINFOHEADER {
				biSize: size_of::<BITMAPINFOHEADER>() as u32,
				biWidth: width,
				biHeight: -height,
				biPlanes: 1,
				biBitCount: 32,
				biCompression: BI_RGB.0,
				..Default::default()
			},
			..Default::default()
		}
	}

	/// This PC's own arrow pointer as its user set it up: their scheme and pointer size.
	pub fn own_pointer() -> Option<Shape> {
		// SAFETY: the shared system cursor is never freed; GetIconInfo's bitmaps are this
		// function's to delete, and GetObjectW writes one BITMAP into the one it is given.
		unsafe {
			let icon = HICON(LoadCursorW(None, IDC_ARROW).ok()?.0);
			let mut info = ICONINFO::default();
			GetIconInfo(icon, &mut info).ok()?;
			let side = |bitmap: HBITMAP| {
				let mut read = BITMAP::default();
				let written = GetObjectW(
					HGDIOBJ(bitmap.0),
					size_of::<BITMAP>() as i32,
					Some((&raw mut read).cast()),
				);
				(written > 0).then_some((read.bmWidth, read.bmHeight))
			};
			// A black-and-white pointer keeps both of its masks in one bitmap, one on the other.
			let size = if info.hbmColor.is_invalid() {
				side(info.hbmMask).map(|(width, height)| (width, height / 2))
			} else {
				side(info.hbmColor)
			};
			for bitmap in [info.hbmColor, info.hbmMask] {
				if !bitmap.is_invalid() {
					let _ = DeleteObject(HGDIOBJ(bitmap.0));
				}
			}
			let (width, height) = size.filter(|&(width, height)| width > 0 && height > 0)?;
			// A bigger one is drawn smaller.
			let scale = (MAX_SIDE as f32 / width.max(height) as f32).min(1.0);
			let fit = |side: i32| ((side as f32 * scale).round() as i32).clamp(1, MAX_SIDE as i32);
			let (width, height) = (fit(width), fit(height));
			let black = draw(icon, width, height, 0)?;
			let white = draw(icon, width, height, 0x00FF_FFFF)?;
			let pixels = black
				.iter()
				.zip(&white)
				.map(|(&black, &white)| see_through(black, white))
				.collect();
			let hot = |at: u32, side: i32| ((at as f32 * scale) as u32).min(side as u32 - 1);
			Shape::new(
				width as u32,
				height as u32,
				(hot(info.xHotspot, width), hot(info.yHotspot, height)),
				pixels,
			)
		}
	}

	/// The pointer drawn the way Windows draws it, over pixels of `fill`.
	///
	/// # Safety
	/// `icon` is a live icon or cursor.
	unsafe fn draw(icon: HICON, width: i32, height: i32, fill: u32) -> Option<Vec<u32>> {
		// SAFETY: GDI objects made and released here; the DIB is read and written through the
		// pointer Windows hands back, within its stated size.
		unsafe {
			let screen = GetDC(None);
			let memory = CreateCompatibleDC(Some(screen));
			ReleaseDC(None, screen);
			let mut bits = std::ptr::null_mut();
			let Ok(bitmap) = CreateDIBSection(
				Some(memory),
				&bitmap_info(width, height),
				DIB_RGB_COLORS,
				&mut bits,
				None,
				0,
			) else {
				let _ = DeleteDC(memory);
				return None;
			};
			let count = (width * height) as usize;
			let old = SelectObject(memory, HGDIOBJ(bitmap.0));
			std::slice::from_raw_parts_mut(bits.cast::<u32>(), count).fill(fill);
			let drawn = DrawIconEx(memory, 0, 0, icon, width, height, 0, None, DI_NORMAL);
			let _ = GdiFlush();
			let pixels = std::slice::from_raw_parts(bits.cast::<u32>(), count).to_vec();
			SelectObject(memory, old);
			let _ = DeleteObject(HGDIOBJ(bitmap.0));
			let _ = DeleteDC(memory);
			drawn.ok().map(|()| pixels)
		}
	}

	struct Layer {
		window: HWND,
		screen: HDC,
		memory: HDC,
		old: HGDIOBJ,
		bitmap: HGDIOBJ,
		pixels: *mut u32,
		size: SIZE,
		hot: (i32, i32),
	}

	impl Layer {
		/// A hidden click-through window holding `shape`, left out of screen captures.
		fn new(shape: &Shape) -> Option<Self> {
			let mut layer = Self::blank(shape.width as i32, shape.height as i32)?;
			layer.hot = (shape.hot.0 as i32, shape.hot.1 as i32);
			layer.pixels().copy_from_slice(&shape.pixels);
			// SAFETY: this thread's window.
			let _ = unsafe { SetWindowDisplayAffinity(layer.window, WDA_EXCLUDEFROMCAPTURE) };
			Some(layer)
		}

		/// Its pixels, premultiplied ARGB from the top left.
		fn pixels(&mut self) -> &mut [u32] {
			// SAFETY: the DIB this layer owns, of exactly this size; GDI is done with it once
			// GdiFlush returns.
			unsafe {
				let _ = GdiFlush();
				std::slice::from_raw_parts_mut(self.pixels, (self.size.cx * self.size.cy) as usize)
			}
		}

		/// A hidden click-through window with nothing in it.
		fn blank(width: i32, height: i32) -> Option<Self> {
			// SAFETY: a window of this thread and GDI objects that Layer releases on drop.
			unsafe {
				let window = CreateWindowExW(
					WS_EX_LAYERED
						| WS_EX_TRANSPARENT
						| WS_EX_TOPMOST | WS_EX_TOOLWINDOW
						| WS_EX_NOACTIVATE,
					w!("STATIC"),
					w!(""),
					WS_POPUP,
					0,
					0,
					0,
					0,
					None,
					None,
					None,
					None,
				)
				.ok()?;
				let screen = GetDC(None);
				let mut bits = std::ptr::null_mut();
				let Ok(bitmap) = CreateDIBSection(
					Some(screen),
					&bitmap_info(width, height),
					DIB_RGB_COLORS,
					&mut bits,
					None,
					0,
				) else {
					ReleaseDC(None, screen);
					let _ = DestroyWindow(window);
					return None;
				};
				let memory = CreateCompatibleDC(Some(screen));
				let bitmap = HGDIOBJ(bitmap.0);
				let old = SelectObject(memory, bitmap);
				Some(Self {
					window,
					screen,
					memory,
					old,
					bitmap,
					pixels: bits.cast(),
					size: SIZE {
						cx: width,
						cy: height,
					},
					hot: (0, 0),
				})
			}
		}

		/// Shows it pointing at `at` with this opacity.
		fn show(&self, at: (i32, i32), alpha: f32) {
			let place = POINT {
				x: at.0 - self.hot.0,
				y: at.1 - self.hot.1,
			};
			self.show_part(place, POINT::default(), self.size, alpha);
		}

		/// Shows the part of `size` at `from` in it at this place on the screen.
		fn show_part(&self, place: POINT, from: POINT, size: SIZE, alpha: f32) {
			let blend = BLENDFUNCTION {
				BlendOp: AC_SRC_OVER as u8,
				BlendFlags: 0,
				SourceConstantAlpha: (alpha.clamp(0.0, 1.0) * 255.0).round() as u8,
				AlphaFormat: AC_SRC_ALPHA as u8,
			};
			// SAFETY: this thread's window and the DCs it made; the structs live on the stack.
			unsafe {
				let _ = UpdateLayeredWindow(
					self.window,
					Some(self.screen),
					Some(&place),
					Some(&size),
					Some(self.memory),
					Some(&from),
					COLORREF(0),
					Some(&blend),
					ULW_ALPHA,
				);
			}
		}

		/// Above windows that came to the front since, and shown when it was not.
		fn top(&self, show: bool) {
			// SAFETY: this thread's window.
			unsafe {
				let _ = SetWindowPos(
					self.window,
					Some(HWND_TOPMOST),
					0,
					0,
					0,
					0,
					SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
				);
				if show {
					let _ = ShowWindow(self.window, SW_SHOWNOACTIVATE);
				}
			}
		}

		fn hide(&self) {
			// SAFETY: this thread's window.
			unsafe {
				let _ = ShowWindow(self.window, SW_HIDE);
			}
		}
	}

	impl Drop for Layer {
		fn drop(&mut self) {
			// SAFETY: releases what Layer::new made, on the same thread.
			unsafe {
				SelectObject(self.memory, self.old);
				let _ = DeleteObject(self.bitmap);
				let _ = DeleteDC(self.memory);
				ReleaseDC(None, self.screen);
				let _ = DestroyWindow(self.window);
			}
		}
	}

	/// The controller's strokes that wait, on a layer the size of the main screen.
	struct Ink {
		layer: Layer,
		/// The part drawn on: left, top, right, bottom.
		used: [i32; 4],
	}

	impl Ink {
		fn new() -> Option<Self> {
			// SAFETY: reads system values.
			let (width, height) =
				unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
			let layer = Layer::blank(width, height)?;
			Some(Self {
				layer,
				used: [0; 4],
			})
		}

		fn draw(&mut self, ways: &[Vec<(i32, i32)>], scale: f32) {
			let SIZE { cx, cy } = self.layer.size;
			let [left, top, right, bottom] = self.used;
			let pixels = self.layer.pixels();
			for y in top..bottom {
				pixels[(y * cx + left) as usize..(y * cx + right) as usize].fill(0);
			}
			// White around the pink, so it shows on every ground.
			let inner = 1.5 * scale;
			for (radius, colour) in [(inner + scale, (255.0, 255.0, 255.0)), (inner, FILL)] {
				for way in ways {
					for (index, &to) in way.iter().enumerate() {
						line(
							pixels,
							cx,
							(way[index.saturating_sub(1)], to),
							radius,
							colour,
						);
					}
				}
			}
			let rim = (inner + scale) as i32 + 2;
			let mut used = [cx, cy, 0, 0];
			for &(x, y) in ways.iter().flatten() {
				used = [
					used[0].min(x - rim).max(0),
					used[1].min(y - rim).max(0),
					used[2].max(x + rim).min(cx),
					used[3].max(y + rim).min(cy),
				];
			}
			self.used = used;
			let [left, top, right, bottom] = used;
			let place = POINT { x: left, y: top };
			let size = SIZE {
				cx: right - left,
				cy: bottom - top,
			};
			if size.cx > 0 && size.cy > 0 {
				self.layer.show_part(place, place, size, 0.85);
			}
		}
	}

	/// This screen's scale: 1 at 96 dpi.
	fn scale() -> f32 {
		// SAFETY: a screen DC, released at once.
		let dpi = unsafe {
			let screen = GetDC(None);
			let dpi = GetDeviceCaps(Some(screen), LOGPIXELSX);
			ReleaseDC(None, screen);
			dpi
		};
		dpi.max(96) as f32 / 96.0
	}

	fn run(ready: &mpsc::SyncSender<Option<u32>>, pictures: &mpsc::Receiver<Shape>) {
		// The controller draws both pointers on their own PC, where they do not lag behind.
		let Some(mut layer) = Layer::new(&arrow(scale())) else {
			let _ = ready.send(None);
			return;
		};
		let mut message = MSG::default();
		// SAFETY: makes this thread's queue before anyone posts to it. A game that uses every core
		// would leave the pointers standing otherwise.
		unsafe {
			let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
			let _ = PeekMessageW(&mut message, None, 0, 0, PM_REMOVE);
			let _ = ready.send(Some(GetCurrentThreadId()));
		}
		// This PC's own pointer while the controller has the cursor.
		let mut stand_in: Option<Layer> = None;
		let mut stood: Option<(i32, i32)> = None;
		let mut at: Option<(i32, i32)> = None;
		let mut moved = Instant::now();
		let mut alpha = 0.0_f32;
		let mut shown = false;
		let mut step = Instant::now();
		let mut topped = Instant::now();
		let mut ink: Option<Ink> = None;
		let mut inked = INKED.load(Ordering::Acquire);
		let mut ink_at = Instant::now();
		loop {
			let wanted = if at.is_some() && moved.elapsed() < IDLE {
				1.0
			} else {
				0.0
			};
			let wait = if alpha != wanted {
				FRAME.as_millis() as u32
			} else if wanted > 0.0 {
				// Wakes when it is time to fade.
				IDLE.saturating_sub(moved.elapsed()).as_millis() as u32 + 1
			} else {
				INFINITE
			};
			let wait = if INKED.load(Ordering::Acquire) == inked {
				wait
			} else {
				wait.min(FRAME.saturating_sub(ink_at.elapsed()).as_millis() as u32 + 1)
			};
			let mut placed = false;
			// SAFETY: this thread's own queue and a stack MSG.
			unsafe {
				let _ = MsgWaitForMultipleObjectsEx(None, wait, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
				while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
					match message.message {
						WM_QUIT => return,
						PLACE => {
							at = Some((message.wParam.0 as isize as i32, message.lParam.0 as i32));
							moved = Instant::now();
							placed = true;
						}
						HIDE => {
							at = None;
							alpha = 0.0;
						}
						RESHAPE => {
							if let Some(next) = pictures.try_iter().last()
								&& let Some(next) = Layer::new(&next)
							{
								layer = next;
								shown = false;
							}
						}
						HELD => {}
						_ => {
							DispatchMessageW(&message);
						}
					}
				}
			}
			let changed = INKED.load(Ordering::Acquire);
			if changed != inked && ink_at.elapsed() >= FRAME {
				(inked, ink_at) = (changed, Instant::now());
				let ways = INK.lock().unwrap_or_else(PoisonError::into_inner).clone();
				if ways.is_empty() {
					ink = None;
				} else {
					let first = ink.is_none();
					if first {
						ink = Ink::new();
					}
					if let Some(ink) = &mut ink {
						ink.draw(&ways, scale());
						if first {
							ink.layer.top(true);
						}
					}
				}
			}
			let theirs = holding();
			if theirs && SHOWN.load(Ordering::Acquire) {
				let home = unpack(HOME.load(Ordering::Acquire));
				if stand_in.is_none() {
					stand_in = own_pointer().and_then(|shape| Layer::new(&shape));
				}
				if let Some(stand_in) = &stand_in
					&& stood != Some(home)
				{
					stand_in.show(home, 1.0);
					if stood.is_none() {
						stand_in.top(true);
					}
					stood = Some(home);
				}
			} else if stood.take().is_some()
				&& let Some(stand_in) = &stand_in
			{
				stand_in.hide();
			}
			let now = Instant::now();
			let elapsed = now.duration_since(step).as_secs_f32();
			step = now;
			let wanted = if at.is_some() && moved.elapsed() < IDLE {
				1.0
			} else {
				0.0
			};
			alpha = if wanted > alpha {
				(alpha + elapsed / FADE_IN).min(wanted)
			} else {
				(alpha - elapsed / FADE_OUT).max(wanted)
			};
			let raise = placed && topped.elapsed() >= TOP_EVERY;
			if raise {
				topped = Instant::now();
			}
			// With the cursor itself there it needs no drawing.
			let there = theirs && THERE.load(Ordering::Acquire);
			match at.filter(|_| alpha > 0.0 && !there) {
				Some(place) => {
					layer.show(place, alpha);
					if !shown || raise {
						layer.top(!shown);
						shown = true;
					}
				}
				None if shown => {
					layer.hide();
					shown = false;
				}
				None => {}
			}
		}
	}
}

/// Elsewhere the host keeps one cursor.
#[cfg(not(target_os = "windows"))]
pub struct PeerCursor;

#[cfg(not(target_os = "windows"))]
impl PeerCursor {
	pub fn start() -> Option<Self> {
		None
	}
	pub fn place(&mut self, _at: Option<(i32, i32)>) {}
	pub fn reshape(&mut self, _shape: Shape) {}
}

#[cfg(not(target_os = "windows"))]
pub fn own_pointer() -> Option<Shape> {
	None
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn host_presses() -> bool {
	false
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn cursor_draws() -> bool {
	false
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn frame() -> Duration {
	Duration::from_millis(16)
}

#[cfg(not(target_os = "windows"))]
fn cursor_look() -> u8 {
	0
}

#[cfg(not(target_os = "windows"))]
fn set_cursor(_at: (i32, i32)) {}

#[cfg(not(target_os = "windows"))]
fn wake_drawer() {}

/// The tests that go through what the hook and the injector share take turns.
#[cfg(test)]
pub(crate) static ALONE: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
	use super::*;

	/// The whole handover on a real desktop, with marked and unmarked input as the controller
	/// and this PC's own hand send it. Everything ends where it began.
	#[cfg(target_os = "windows")]
	#[test]
	#[ignore = "moves this PC's cursor for a second"]
	#[allow(unsafe_code)]
	fn this_pcs_own_hand_takes_the_cursor_back_from_the_controller() {
		use crate::remote_input::cursor_place;
		use windows::Win32::UI::Input::KeyboardAndMouse::{
			INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput,
		};
		let nudge = |dx: i32| {
			let input = INPUT {
				r#type: INPUT_MOUSE,
				Anonymous: INPUT_0 {
					mi: MOUSEINPUT {
						dx,
						dwFlags: MOUSEEVENTF_MOVE,
						..Default::default()
					},
				},
			};
			// SAFETY: one well-formed input record.
			unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
			std::thread::sleep(Duration::from_millis(60));
		};
		let peer = PeerCursor::start().expect("the pointer");
		std::thread::sleep(HAND_RESTS + Duration::from_millis(100));
		assert!(hand_rests());
		let home = cursor_place().expect("the cursor");
		assert!(hold(home, false, true) && point((400, 300)));
		assert_eq!(
			(cursor_place(), own_place()),
			(Some((400, 300)), Some(home))
		);
		// Its first motion brings the cursor home, that motion included.
		nudge(20);
		assert!(taken() && !holding());
		let back = cursor_place().expect("the cursor");
		assert!(back.0 > home.0 && (back.1 - home.1).abs() <= 1);
		// While the controller presses, its motion moves only where its pointer is.
		assert!(hold(back, true, true) && point((400, 300)));
		nudge(20);
		assert_eq!(cursor_place(), Some((400, 300)));
		assert!(own_place().expect("the stand-in").0 > back.0);
		release();
		set_cursor(home);
		drop(peer);
	}

	#[cfg(target_os = "windows")]
	#[test]
	fn this_pcs_own_pointer_points_from_inside_a_picture_with_both_clear_and_solid_pixels() {
		let own = own_pointer().expect("this PC's pointer");
		assert!(own.hot.0 < own.width && own.hot.1 < own.height);
		assert!(own.pixels.iter().any(|pixel| pixel >> 24 == 255));
		assert!(own.pixels.iter().any(|pixel| pixel >> 24 == 0));
	}

	#[test]
	fn what_shows_through_a_pointer_is_its_clear_part() {
		// Solid red, clear, and half-clear white over black and over white.
		assert_eq!(see_through(0x00FF_0000, 0x00FF_0000), 0xFFFF_0000);
		assert_eq!(see_through(0, 0x00FF_FFFF), 0);
		assert_eq!(see_through(0x0080_8080, 0x00FF_FFFF) >> 24, 0x80);
		// Inverting pixels show white.
		assert_eq!(see_through(0x00FF_FFFF, 0), 0xFFFF_FFFF);
	}

	#[test]
	fn a_shape_points_inside_itself_and_never_glows() {
		assert!(Shape::new(2, 2, (2, 0), vec![0; 4]).is_none());
		assert!(Shape::new(0, 2, (0, 0), Vec::new()).is_none());
		assert!(Shape::new(MAX_SIDE + 1, 1, (0, 0), vec![0; MAX_SIDE as usize + 1]).is_none());
		let shape = Shape::new(1, 1, (0, 0), vec![0x10FF_FFFF]).expect("a pixel");
		assert_eq!(shape.pixels, [0x1010_1010]);
	}

	#[test]
	fn the_arrow_is_pink_inside_white_at_the_rim_and_clear_around() {
		let Shape {
			pixels,
			width,
			height,
			hot,
		} = arrow(1.0);
		let (width, tip) = (width as i32, hot.0 as i32);
		let at = |x: i32, y: i32| pixels[(y * width + x) as usize];
		assert_eq!(pixels.len(), (width as u32 * height) as usize);
		// Deep inside the body: opaque pink.
		let body = at(tip + 3, tip + 9);
		assert_eq!(body >> 24, 255);
		assert_eq!((body >> 16) & 255, 214);
		// Just outside the left edge: the white rim.
		let rim = at(tip - 1, tip + 9);
		assert!(rim >> 24 > 200 && (rim >> 8) & 255 > 200);
		// The far corner: nothing.
		assert_eq!(at(width - 1, 0) >> 24, 0);
		// Bigger screens get a bigger arrow.
		let bigger = arrow(2.0);
		assert!(bigger.width > width as u32 && bigger.height > height);
	}

	#[test]
	fn a_line_is_solid_inside_soft_at_the_rim_and_stays_on_the_screen() {
		let (width, height) = (60, 40);
		for ends in [((10, 10), (50, 30)), ((20, 35), (25, 5)), ((8, 8), (8, 8))] {
			let mut pixels = vec![0; (width * height) as usize];
			line(&mut pixels, width, ends, 3.0, (255.0, 255.0, 255.0));
			let alpha = |x: i32, y: i32| pixels[(y * width + x) as usize] >> 24;
			let ((x0, y0), (x1, y1)) = ends;
			for part in 0..=8 {
				assert_eq!(
					alpha(x0 + (x1 - x0) * part / 8, y0 + (y1 - y0) * part / 8),
					255
				);
			}
			assert!(
				pixels
					.iter()
					.any(|&pixel| (1..255).contains(&(pixel >> 24)))
			);
			assert!(pixels.iter().filter(|&&pixel| pixel != 0).count() < 420);
		}
		let mut pixels = vec![0; (width * height) as usize];
		line(&mut pixels, width, ((-30, -30), (90, 70)), 3.0, FILL);
	}

	#[test]
	fn this_pcs_own_pointer_stays_when_the_controller_takes_the_cursor_in_mid_motion() {
		let _alone = ALONE.lock().unwrap_or_else(PoisonError::into_inner);
		let (home, theirs) = ((100, 900), (500, 200));
		TAKEN.store(false, Ordering::Release);
		assert!(hold(home, true, true));
		put(theirs);
		// On a busy PC the motion comes later than usual.
		for late in [false, true] {
			if late {
				PUT_AT.store(0, Ordering::Release);
				std::thread::sleep(Duration::from_millis(5));
			}
			// Worked out from before the cursor left, and from where it is now.
			assert_eq!(moved_by((103, 901), theirs), (3, 1));
			assert_eq!(moved_by((560, 201), theirs), (60, 1));
		}
		assert_eq!(release(), home);
	}

	#[test]
	fn a_held_back_pointer_keeps_its_place_through_packing() {
		for at in [(0, 0), (-1920, 1080), (i32::MAX, i32::MIN)] {
			assert_eq!(unpack(pack(at)), at);
		}
	}
}
