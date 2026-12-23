//! Two pointers on the host's screen during remote control, in windows no screen capture shows.
//!
//! Windows has one cursor. While this PC's own hand rests, the controller has it, so everything
//! under their pointer answers as it does to a mouse (hover, menus, tooltips, the text cursor),
//! and a stand-in keeps this PC's own pointer in sight where it was. A mouse hook sees this
//! PC's own hand: its first motion, press or wheel step brings the cursor home before it counts.
//! A press wins over whatever the controller holds. While both hands move, the cursor is this
//! PC's, the controller's pointer is drawn in the picture it has on their PC, and it borrows the
//! cursor only for a press, the wheel or a drag, during which this PC's own motion moves the
//! stand-in. The controller's pointer carries their name.
//!
//! A game that hides the cursor has no pointer to keep apart: there both hands count, as two
//! mice on one PC do.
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

/// The controller takes the cursor from `home`, where this PC's own pointer stays in sight, to
/// point with or (`press`) to press, drag or scroll. False when this PC's own hand took it back
/// a moment ago, which the controller's side has to see first.
pub(crate) fn hold(home: (i32, i32), press: bool) -> bool {
	let _cursor = cursor();
	if TAKEN.load(Ordering::Acquire) {
		return false;
	}
	if HOLD.load(Ordering::Acquire) == FREE {
		HOME.store(pack(home), Ordering::Release);
	}
	HOLD.store(if press { PRESS } else { HOVER }, Ordering::Release);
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
		set_cursor(at);
		if !THERE.swap(true, Ordering::AcqRel) {
			wake_drawer();
		}
	}
	theirs
}

/// This PC's own hand took the cursor back since the controller last got it.
pub(crate) fn taken() -> bool {
	TAKEN.swap(false, Ordering::AcqRel)
}

fn holding() -> bool {
	HOLD.load(Ordering::Acquire) != FREE
}

/// The controller has the cursor, and this PC's own pointer shows as a stand-in.
pub fn apart() -> bool {
	holding()
}

/// This PC's own pointer: where its stand-in is while the controller has the cursor.
pub fn own_place() -> Option<(i32, i32)> {
	if holding() {
		Some(unpack(HOME.load(Ordering::Acquire)))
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
fn clock() -> u64 {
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
pub(crate) use windows_cursor::host_presses;
#[cfg(target_os = "windows")]
pub use windows_cursor::{PeerCursor, own_pointer};
#[cfg(target_os = "windows")]
use windows_cursor::{cursor_look, set_cursor, wake_drawer};

#[cfg(target_os = "windows")]
mod windows_cursor {
	use super::{
		DRAWER, FADE_IN, FADE_OUT, FREE, HOLD, HOME, HOOKED, HOVER, IDLE, MAX_SIDE, PEER_HELD,
		PRESS, PRESSED, SEEN, Shape, TAKEN, THERE, TOOK, TOUCHED, arrow, clock, holding, pack,
		see_through, unpack,
	};
	use crate::remote_input::INJECTED_MARK;
	use std::sync::atomic::Ordering;
	use std::sync::mpsc;
	use std::thread::JoinHandle;
	use std::time::{Duration, Instant};
	use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
	use windows::Win32::Graphics::Gdi::{
		AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BI_RGB, BITMAP, BITMAPINFO,
		BITMAPINFOHEADER, BLENDFUNCTION, CLIP_DEFAULT_PRECIS, CreateCompatibleDC, CreateDIBSection,
		CreateFontW, DEFAULT_CHARSET, DIB_RGB_COLORS, DT_CALCRECT, DT_END_ELLIPSIS, DT_NOPREFIX,
		DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, FW_SEMIBOLD, GdiFlush, GetDC,
		GetDeviceCaps, GetObjectW, HBITMAP, HDC, HGDIOBJ, LOGPIXELSX, OUT_DEFAULT_PRECIS,
		ReleaseDC, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
	};
	use windows::Win32::System::LibraryLoader::GetModuleHandleW;
	use windows::Win32::System::Threading::{
		GetCurrentThread, GetCurrentThreadId, INFINITE, SetThreadPriority,
		THREAD_PRIORITY_TIME_CRITICAL,
	};
	use windows::Win32::UI::Input::KeyboardAndMouse::{
		GetAsyncKeyState, INPUT, INPUT_0, INPUT_MOUSE, MOUSE_EVENT_FLAGS, MOUSEEVENTF_HWHEEL,
		MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
		MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
		MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON, VK_XBUTTON1,
		VK_XBUTTON2,
	};
	use windows::Win32::UI::WindowsAndMessaging::{
		CURSORINFO, CallNextHookEx, CreateWindowExW, DI_NORMAL, DestroyWindow, DispatchMessageW,
		DrawIconEx, GetCursorInfo, GetCursorPos, GetIconInfo, GetMessageW, GetSystemMetrics,
		HC_ACTION, HICON, HWND_TOPMOST, ICONINFO, IDC_APPSTARTING, IDC_ARROW, IDC_CROSS, IDC_HAND,
		IDC_HELP, IDC_IBEAM, IDC_NO, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE,
		IDC_SIZEWE, IDC_WAIT, LoadCursorW, MSG, MSLLHOOKSTRUCT, MWMO_INPUTAVAILABLE,
		MsgWaitForMultipleObjectsEx, PM_NOREMOVE, PM_REMOVE, PeekMessageW, PostThreadMessageW,
		QS_ALLINPUT, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_SWAPBUTTON, SM_XVIRTUALSCREEN,
		SM_YVIRTUALSCREEN, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
		SetCursorPos, SetWindowDisplayAffinity, SetWindowPos, SetWindowsHookExW, ShowWindow,
		ULW_ALPHA, UnhookWindowsHookEx, UpdateLayeredWindow, WDA_EXCLUDEFROMCAPTURE, WH_MOUSE_LL,
		WM_APP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL,
		WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_XBUTTONDOWN,
		WM_XBUTTONUP, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
		WS_EX_TRANSPARENT, WS_POPUP, XBUTTON1, XBUTTON2,
	};
	use windows::core::{PCWSTR, w};

	const PLACE: u32 = WM_APP;
	const HIDE: u32 = WM_APP + 1;
	/// A new picture of the controller's pointer waits in the channel.
	const RESHAPE: u32 = WM_APP + 2;
	/// The cursor changed hands, or this PC's own pointer moved meanwhile.
	const HELD: u32 = WM_APP + 3;
	/// Marks this PC's own press or wheel step sent again after the cursor came home, so the hook
	/// lets it pass.
	const REPLAY_MARK: usize = INJECTED_MARK + 1;
	/// Animation steps while it shows or fades.
	const FRAME: Duration = Duration::from_millis(16);
	/// Back above windows that came to the front at most this often while it moves.
	const TOP_EVERY: Duration = Duration::from_millis(500);

	/// The pointer's window, the mouse hook and their threads; dropping it takes both away.
	pub struct PeerCursor {
		pub(super) thread_id: u32,
		thread: Option<JoinHandle<()>>,
		hook: Option<(u32, JoinHandle<()>)>,
		shapes: mpsc::Sender<Shape>,
		last: Option<(i32, i32)>,
	}

	impl PeerCursor {
		/// `name` goes beside the controller's pointer.
		pub fn start(name: &str) -> Option<Self> {
			// Whatever an earlier session left.
			super::release();
			super::taken();
			let (ready, started) = mpsc::sync_channel(1);
			let (shapes, pictures) = mpsc::channel();
			let name = name.to_owned();
			let thread = std::thread::Builder::new()
				.name("peer-cursor".to_owned())
				.spawn(move || run(&name, &ready, &pictures))
				.ok()?;
			let thread_id = match started.recv() {
				Ok(Some(thread_id)) => thread_id,
				_ => {
					let _ = thread.join();
					return None;
				}
			};
			DRAWER.store(thread_id, Ordering::Release);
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
			Some(Self {
				thread_id,
				thread: Some(thread),
				hook,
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
			// The hook first: this PC's mouse is never held back without it.
			if let Some((id, hook)) = self.hook.take() {
				// SAFETY: as in post.
				let _ = unsafe { PostThreadMessageW(id, WM_QUIT, WPARAM(0), LPARAM(0)) };
				let _ = hook.join();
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
		let mut info = CURSORINFO {
			cbSize: size_of::<CURSORINFO>() as u32,
			..Default::default()
		};
		// SAFETY: a stack struct with its size set; the shared system cursors are never freed.
		unsafe {
			if GetCursorInfo(&mut info).is_err() || info.hCursor.is_invalid() {
				return 0;
			}
			[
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
			.position(|system| LoadCursorW(None, system).is_ok_and(|system| system == info.hCursor))
			.unwrap_or(0) as u8
		}
	}

	/// This PC's own hand holds a mouse button.
	pub(crate) fn host_presses() -> bool {
		let pressed = PRESSED.load(Ordering::Acquire);
		if pressed == 0 {
			return false;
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
			// Everything but the controller's input, which the injector marks, is this PC's own
			// hand: also when mouse software replays it and Windows calls it injected.
			if ![INJECTED_MARK, REPLAY_MARK].contains(&info.dwExtraInfo) {
				// Also what is held back below: the hand that scrolls is not at rest.
				TOUCHED.store(clock(), Ordering::Release);
				if own(wparam.0 as u32, info) {
					return LRESULT(1);
				}
			}
		}
		// SAFETY: forwards this call's own arguments down the hook chain.
		unsafe { CallNextHookEx(None, code, wparam, lparam) }
	}

	/// Notes this PC's own hand and brings the cursor home for it; true to hold the event back.
	fn own(message: u32, info: &MSLLHOOKSTRUCT) -> bool {
		let hold = HOLD.load(Ordering::Acquire);
		let button = match message {
			WM_LBUTTONDOWN | WM_LBUTTONUP => 1,
			WM_RBUTTONDOWN | WM_RBUTTONUP => 2,
			WM_MBUTTONDOWN | WM_MBUTTONUP => 4,
			WM_XBUTTONDOWN | WM_XBUTTONUP if (info.mouseData >> 16) as u16 == XBUTTON1 => 8,
			WM_XBUTTONDOWN | WM_XBUTTONUP => 16,
			_ => 0,
		};
		match message {
			WM_MOUSEMOVE if hold != FREE => {
				let mut at = POINT::default();
				// SAFETY: writes the one point it is given. Before this move, the cursor is where
				// the controller put it: the difference is this PC's own motion.
				if unsafe { GetCursorPos(&mut at) }.is_ok() {
					let (dx, dy) = (info.pt.x - at.x, info.pt.y - at.y);
					let _ = HOME.fetch_update(Ordering::AcqRel, Ordering::Acquire, |home| {
						let (x, y) = unpack(home);
						Some(pack(on_desk(x.saturating_add(dx), y.saturating_add(dy))))
					});
				}
				if hold == HOVER {
					take_back();
				} else {
					wake_drawer();
				}
				true
			}
			WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN => {
				if PRESSED.fetch_or(button, Ordering::AcqRel) & button == 0 {
					SEEN.fetch_add(1, Ordering::Relaxed);
				}
				if hold == FREE {
					return false;
				}
				// The press belongs where this PC's own pointer is.
				take_back();
				replay(&[press(button, true, REPLAY_MARK)]);
				true
			}
			WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP | WM_XBUTTONUP => {
				PRESSED.fetch_and(!button, Ordering::AcqRel);
				false
			}
			WM_MOUSEWHEEL | WM_MOUSEHWHEEL if hold != FREE => {
				if hold == HOVER {
					take_back();
					let flags = if message == WM_MOUSEWHEEL {
						MOUSEEVENTF_WHEEL
					} else {
						MOUSEEVENTF_HWHEEL
					};
					let delta = i32::from((info.mouseData >> 16) as i16);
					replay(&[mouse(delta as u32, flags, REPLAY_MARK)]);
				}
				true
			}
			_ => false,
		}
	}

	/// This PC's own hand gets the cursor, at its own pointer. What the controller holds goes up
	/// first, where it is.
	fn take_back() {
		let _cursor = super::cursor();
		if HOLD.swap(FREE, Ordering::AcqRel) == PRESS {
			let held = PEER_HELD.swap(0, Ordering::AcqRel);
			let ups: Vec<INPUT> = [1, 2, 4, 8, 16]
				.into_iter()
				.filter(|bit| held & bit != 0)
				.map(|bit| press(bit, false, INJECTED_MARK))
				.collect();
			replay(&ups);
		}
		TAKEN.store(true, Ordering::Release);
		THERE.store(false, Ordering::Release);
		TOOK.fetch_add(1, Ordering::Relaxed);
		set_cursor(unpack(HOME.load(Ordering::Acquire)));
		wake_drawer();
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
		size: SIZE,
		hot: (i32, i32),
	}

	impl Layer {
		/// A hidden click-through window holding `shape`, left out of screen captures.
		fn new(shape: &Shape) -> Option<Self> {
			// SAFETY: a window of this thread and GDI objects that Layer releases on drop. The
			// DIB is written through the pointer Windows hands back, within its stated size.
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
				let _ = SetWindowDisplayAffinity(window, WDA_EXCLUDEFROMCAPTURE);
				let (width, height) = (shape.width as i32, shape.height as i32);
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
				std::ptr::copy_nonoverlapping(
					shape.pixels.as_ptr(),
					bits.cast::<u32>(),
					shape.pixels.len(),
				);
				let memory = CreateCompatibleDC(Some(screen));
				let bitmap = HGDIOBJ(bitmap.0);
				let old = SelectObject(memory, bitmap);
				Some(Self {
					window,
					screen,
					memory,
					old,
					bitmap,
					size: SIZE {
						cx: width,
						cy: height,
					},
					hot: (shape.hot.0 as i32, shape.hot.1 as i32),
				})
			}
		}

		/// Shows it pointing at `at` with this opacity.
		fn show(&self, at: (i32, i32), alpha: f32) {
			let blend = BLENDFUNCTION {
				BlendOp: AC_SRC_OVER as u8,
				BlendFlags: 0,
				SourceConstantAlpha: (alpha.clamp(0.0, 1.0) * 255.0).round() as u8,
				AlphaFormat: AC_SRC_ALPHA as u8,
			};
			let place = POINT {
				x: at.0 - self.hot.0,
				y: at.1 - self.hot.1,
			};
			// SAFETY: this thread's window and the DCs it made; the structs live on the stack.
			unsafe {
				let _ = UpdateLayeredWindow(
					self.window,
					Some(self.screen),
					Some(&place),
					Some(&self.size),
					Some(self.memory),
					Some(&POINT::default()),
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

	/// The controller's name in a pink pill, to go beside their pointer.
	pub(super) fn name_tag(name: &str, scale: f32) -> Option<Shape> {
		let name = name.trim();
		if name.is_empty() {
			return None;
		}
		let px = |points: f32| (points * scale).round() as i32;
		let (pad, height, longest) = (px(8.0), px(20.0), px(150.0));
		// DrawTextW may write past the end while it shortens with an ellipsis.
		let mut text: Vec<u16> = name
			.chars()
			.take(64)
			.collect::<String>()
			.encode_utf16()
			.collect();
		let length = text.len();
		text.resize(length + 4, 0);
		// SAFETY: GDI objects made, selected and released here; the DIB is read through the
		// pointer Windows hands back, within its stated size.
		let (width, ink) = unsafe {
			let screen = GetDC(None);
			let memory = CreateCompatibleDC(Some(screen));
			ReleaseDC(None, screen);
			let font = CreateFontW(
				-px(12.0),
				0,
				0,
				0,
				FW_SEMIBOLD.0 as i32,
				0,
				0,
				0,
				DEFAULT_CHARSET,
				OUT_DEFAULT_PRECIS,
				CLIP_DEFAULT_PRECIS,
				ANTIALIASED_QUALITY,
				0,
				w!("Segoe UI"),
			);
			let old_font = SelectObject(memory, HGDIOBJ(font.0));
			let line = DT_SINGLELINE | DT_NOPREFIX;
			let mut area = RECT::default();
			DrawTextW(memory, &mut text[..length], &mut area, line | DT_CALCRECT);
			let inside = area.right.clamp(1, longest);
			let width = inside + 2 * pad;
			let mut bits = std::ptr::null_mut();
			let ink = CreateDIBSection(
				Some(memory),
				&bitmap_info(width, height),
				DIB_RGB_COLORS,
				&mut bits,
				None,
				0,
			)
			.ok()
			.map(|bitmap| {
				let old = SelectObject(memory, HGDIOBJ(bitmap.0));
				SetBkMode(memory, TRANSPARENT);
				SetTextColor(memory, COLORREF(0x00FF_FFFF));
				let mut place = RECT {
					left: pad,
					top: 0,
					right: pad + inside,
					bottom: height,
				};
				DrawTextW(
					memory,
					&mut text[..length],
					&mut place,
					line | DT_VCENTER | DT_END_ELLIPSIS,
				);
				let _ = GdiFlush();
				let count = (width * height) as usize;
				let ink = std::slice::from_raw_parts(bits.cast::<u32>(), count).to_vec();
				SelectObject(memory, old);
				let _ = DeleteObject(HGDIOBJ(bitmap.0));
				ink
			});
			SelectObject(memory, old_font);
			let _ = DeleteObject(HGDIOBJ(font.0));
			let _ = DeleteDC(memory);
			(width, ink?)
		};
		// White text on black says how much of each pixel is ink.
		let radius = height as f32 / 2.0;
		let pixels = ink
			.iter()
			.enumerate()
			.map(|(index, ink)| {
				let (x, y) = (index as i32 % width, index as i32 / width);
				let (x, y) = (x as f32 + 0.5, y as f32 + 0.5);
				let near = x.clamp(radius, width as f32 - radius);
				let away = ((x - near).powi(2) + (y - radius).powi(2)).sqrt();
				let pill = (radius - away + 0.5).clamp(0.0, 1.0);
				let ink = ((ink >> 8) & 255) as f32 / 255.0;
				let channel = |fill: f32| ((fill + (255.0 - fill) * ink) * pill).round() as u32;
				let (red, green, blue) = super::FILL;
				(((pill * 255.0).round() as u32) << 24)
					| (channel(red) << 16)
					| (channel(green) << 8)
					| channel(blue)
			})
			.collect();
		Some(Shape {
			width: width as u32,
			height: height as u32,
			hot: (0, 0),
			pixels,
		})
	}

	fn run(name: &str, ready: &mpsc::SyncSender<Option<u32>>, pictures: &mpsc::Receiver<Shape>) {
		// The controller draws both pointers on their own PC, where they do not lag behind.
		let scale = scale();
		let Some(mut layer) = Layer::new(&arrow(scale)) else {
			let _ = ready.send(None);
			return;
		};
		let tag = name_tag(name, scale).and_then(|tag| Layer::new(&tag));
		let beside = |(x, y): (i32, i32)| {
			let px = |points: f32| (points * scale).round() as i32;
			(x + px(14.0), y + px(20.0))
		};
		let mut message = MSG::default();
		// SAFETY: makes this thread's queue before anyone posts to it.
		unsafe {
			let _ = PeekMessageW(&mut message, None, 0, 0, PM_REMOVE);
			let _ = ready.send(Some(GetCurrentThreadId()));
		}
		// This PC's own pointer while the controller has the cursor.
		let mut stand_in: Option<Layer> = None;
		let mut stood: Option<(i32, i32)> = None;
		let mut at: Option<(i32, i32)> = None;
		let mut moved = Instant::now();
		let mut alpha = 0.0_f32;
		// What shows: the pointer, its name.
		let mut shown = (false, false);
		let mut step = Instant::now();
		let mut topped = Instant::now();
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
								shown.0 = false;
							}
						}
						HELD => {}
						_ => {
							DispatchMessageW(&message);
						}
					}
				}
			}
			let theirs = holding();
			if theirs {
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
			let draw = |layer: &Layer, was: &mut bool, place: Option<(i32, i32)>| match place {
				Some(place) if alpha > 0.0 => {
					layer.show(place, alpha);
					if !*was || raise {
						layer.top(!*was);
						*was = true;
					}
				}
				_ if *was => {
					layer.hide();
					*was = false;
				}
				_ => {}
			};
			// With the cursor itself there, only the name goes with it.
			let there = theirs && THERE.load(Ordering::Acquire);
			draw(&layer, &mut shown.0, at.filter(|_| !there));
			if let Some(tag) = &tag {
				draw(tag, &mut shown.1, at.map(beside));
			}
		}
	}
}

/// Elsewhere the host keeps one cursor.
#[cfg(not(target_os = "windows"))]
pub struct PeerCursor;

#[cfg(not(target_os = "windows"))]
impl PeerCursor {
	pub fn start(_name: &str) -> Option<Self> {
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
fn cursor_look() -> u8 {
	0
}

#[cfg(not(target_os = "windows"))]
fn set_cursor(_at: (i32, i32)) {}

#[cfg(not(target_os = "windows"))]
fn wake_drawer() {}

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
		let peer = PeerCursor::start("Test").expect("the pointer");
		std::thread::sleep(HAND_RESTS + Duration::from_millis(100));
		assert!(hand_rests());
		let home = cursor_place().expect("the cursor");
		assert!(hold(home, false) && point((400, 300)));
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
		assert!(hold(back, true) && point((400, 300)));
		nudge(20);
		assert_eq!(cursor_place(), Some((400, 300)));
		assert!(own_place().expect("the stand-in").0 > back.0);
		release();
		set_cursor(home);
		drop(peer);
	}

	/// With `LEECH_TAG` naming a file, writes the name tag there as raw RGBA to look at.
	#[cfg(target_os = "windows")]
	#[test]
	fn a_name_tag_is_a_pink_pill_with_white_text() {
		assert!(windows_cursor::name_tag("  ", 1.0).is_none());
		for scale in [1.0, 1.5] {
			let tag = windows_cursor::name_tag("Marta", scale).expect("a tag");
			let at = |x: u32, y: u32| tag.pixels[(y * tag.width + x) as usize];
			assert_eq!(at(0, 0) >> 24, 0, "round corners");
			assert_eq!(at(tag.width / 2, 1), 0xFFD6_336C, "pink above the text");
			assert!(tag.pixels.contains(&0xFFFF_FFFF), "white text");
			if let Some(path) = std::env::var_os("LEECH_TAG") {
				let bytes: Vec<u8> = tag
					.pixels
					.iter()
					.flat_map(|pixel| {
						let [blue, green, red, alpha] = pixel.to_le_bytes();
						[red, green, blue, alpha]
					})
					.collect();
				std::fs::write(path, bytes).expect("written");
				println!("{}x{}", tag.width, tag.height);
			}
		}
		// A long name is cut, not spread over the screen.
		let long = windows_cursor::name_tag(&"Wide name ".repeat(12), 1.0).expect("a tag");
		assert!(long.width <= 166);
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
	fn a_held_back_pointer_keeps_its_place_through_packing() {
		for at in [(0, 0), (-1920, 1080), (i32::MAX, i32::MIN)] {
			assert_eq!(unpack(pack(at)), at);
		}
	}
}
