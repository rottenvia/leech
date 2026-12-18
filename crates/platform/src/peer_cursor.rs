//! The controller's own pointer on the host's screen during remote control, in the picture the
//! controller has on their own PC (a pink arrow until it arrives), in a click-through window
//! the screen capture leaves out. It fades once the controller's mouse rests.
//!
//! Windows has one cursor, which the controller borrows for a press, wheel or drag. Meanwhile
//! a mouse hook holds this PC's own mouse back: its motion moves a stand-in of this PC's
//! pointer, where the cursor goes afterwards, so neither hand drags what the other holds. A
//! press of this PC's own keeps the controller's presses back until it lets go. A game that
//! hides the cursor takes one mouse: this PC's own hand has it while it holds a button and
//! until it rested [`HAND_RESTS`], the controller after that. Games read raw input, which no
//! hook holds back: this PC's own motion still reaches a game during the controller's press.
#![allow(unsafe_code)]

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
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

/// A game that hides this PC's cursor goes to the controller once this PC's own mouse rested
/// this long.
pub const HAND_RESTS: Duration = Duration::from_millis(600);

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

/// The controller has this PC's cursor: its own mouse is held back.
static HOLDING: AtomicBool = AtomicBool::new(false);
/// Where this PC's own pointer is meanwhile, x and y packed.
static HOME: AtomicU64 = AtomicU64::new(0);
/// The mouse hook runs, so held-back motion moves [`HOME`].
static HOOKED: AtomicBool = AtomicBool::new(false);
/// Buttons this PC's own hand holds, as the hook saw them.
static PRESSED: AtomicU8 = AtomicU8::new(0);
/// When this PC's own hand last used its mouse, as [`clock`] milliseconds; 0 never.
static TOUCHED: AtomicU64 = AtomicU64::new(0);
/// When the controller's last button went down or up, as [`clock`] milliseconds; 0 never.
static PEER_BUTTON: AtomicU64 = AtomicU64::new(0);
/// Buttons the controller holds, as bits like [`PRESSED`].
static PEER_HELD: AtomicU8 = AtomicU8::new(0);
/// A button down this long after the controller's last one is not theirs.
const PEER_QUIET: Duration = Duration::from_millis(250);
/// In [`PRESSED`]: a button of this PC's own that only the key state showed.
const UNSEEN: u8 = 0x80;
/// Presses of this PC's own hand the hook saw, and ones it missed, since [`own_presses`].
static SEEN: AtomicU32 = AtomicU32::new(0);
static MISSED: AtomicU32 = AtomicU32::new(0);
/// Buttons pressed while held back, whose release is held back too.
static SWALLOWED: AtomicU8 = AtomicU8::new(0);
/// The pointer window's thread, woken when this PC's own pointer moves while held back.
static DRAWER: AtomicU32 = AtomicU32::new(0);

fn pack((x, y): (i32, i32)) -> u64 {
	(u64::from(x as u32) << 32) | u64::from(y as u32)
}

fn unpack(packed: u64) -> (i32, i32) {
	((packed >> 32) as u32 as i32, packed as u32 as i32)
}

/// Holds this PC's own mouse back while the controller has the cursor, from `home`, where its
/// pointer was.
pub(crate) fn hold(home: (i32, i32)) {
	HOME.store(pack(home), Ordering::Release);
	HOLDING.store(true, Ordering::Release);
}

/// Lets this PC's own mouse go: where its pointer went meanwhile.
pub(crate) fn release() -> (i32, i32) {
	HOLDING.store(false, Ordering::Release);
	unpack(HOME.load(Ordering::Acquire))
}

fn holding() -> bool {
	HOLDING.load(Ordering::Acquire)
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

/// This PC's own hand has the mouse: it holds a button, or in a game (`game`, the cursor
/// hidden) it used the mouse within [`HAND_RESTS`]. The controller's mouse waits meanwhile.
pub fn host_hand(game: bool) -> bool {
	host_presses() || (game && since(&TOUCHED) < HAND_RESTS)
}

/// The controller's button `bit` just went down or up.
pub(crate) fn peer_button(bit: u8, down: bool) {
	PEER_BUTTON.store(clock(), Ordering::Release);
	if down {
		PEER_HELD.fetch_or(bit, Ordering::AcqRel);
	} else {
		PEER_HELD.fetch_and(!bit, Ordering::AcqRel);
	}
}

/// Presses of this PC's own hand since the last call: how many the mouse hook saw, and how
/// many only the key state showed (a program running as administrator in front, or Windows
/// dropped the hook).
pub fn own_presses() -> (u32, u32) {
	(
		SEEN.swap(0, Ordering::AcqRel),
		MISSED.swap(0, Ordering::AcqRel),
	)
}

#[cfg(target_os = "windows")]
use windows_cursor::host_presses;
#[cfg(target_os = "windows")]
pub use windows_cursor::{PeerCursor, own_pointer};

#[cfg(target_os = "windows")]
mod windows_cursor {
	use super::{
		DRAWER, FADE_IN, FADE_OUT, HOME, HOOKED, IDLE, MAX_SIDE, MISSED, PEER_BUTTON, PEER_HELD,
		PEER_QUIET, PRESSED, SEEN, SWALLOWED, Shape, TOUCHED, UNSEEN, arrow, clock, holding, pack,
		see_through, since, unpack,
	};
	use crate::remote_input::INJECTED_MARK;
	use std::sync::atomic::Ordering;
	use std::sync::mpsc;
	use std::thread::JoinHandle;
	use std::time::{Duration, Instant};
	use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
	use windows::Win32::Graphics::Gdi::{
		AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
		CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush,
		GetDC, GetDeviceCaps, GetObjectW, HBITMAP, HDC, HGDIOBJ, LOGPIXELSX, ReleaseDC,
		SelectObject,
	};
	use windows::Win32::System::LibraryLoader::GetModuleHandleW;
	use windows::Win32::System::Threading::{
		GetCurrentThread, GetCurrentThreadId, INFINITE, SetThreadPriority,
		THREAD_PRIORITY_TIME_CRITICAL,
	};
	use windows::Win32::UI::Input::KeyboardAndMouse::{
		GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON, VK_XBUTTON1, VK_XBUTTON2,
	};
	use windows::Win32::UI::WindowsAndMessaging::{
		CallNextHookEx, CreateWindowExW, DI_NORMAL, DestroyWindow, DispatchMessageW, DrawIconEx,
		GetCursorPos, GetIconInfo, GetMessageW, GetSystemMetrics, HC_ACTION, HICON, HWND_TOPMOST,
		ICONINFO, IDC_ARROW, LoadCursorW, MSG, MSLLHOOKSTRUCT, MWMO_INPUTAVAILABLE,
		MsgWaitForMultipleObjectsEx, PM_NOREMOVE, PM_REMOVE, PeekMessageW, PostThreadMessageW,
		QS_ALLINPUT, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
		SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
		SetWindowDisplayAffinity, SetWindowPos, SetWindowsHookExW, ShowWindow, ULW_ALPHA,
		UnhookWindowsHookEx, UpdateLayeredWindow, WDA_EXCLUDEFROMCAPTURE, WH_MOUSE_LL, WM_APP,
		WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE,
		WM_MOUSEWHEEL, WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_XBUTTONDOWN, WM_XBUTTONUP,
		WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
		WS_POPUP, XBUTTON1,
	};
	use windows::core::{PCWSTR, w};

	const PLACE: u32 = WM_APP;
	const HIDE: u32 = WM_APP + 1;
	/// A new picture of the controller's pointer waits in the channel.
	const RESHAPE: u32 = WM_APP + 2;
	/// The hold began or ended, or this PC's own pointer moved meanwhile.
	const HELD: u32 = WM_APP + 3;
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
		held: bool,
	}

	impl PeerCursor {
		pub fn start() -> Option<Self> {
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
			// Without the hook this PC's mouse still moves the borrowed cursor, as it did.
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
				held: false,
			})
		}

		/// Puts the tip on this virtual-desktop pixel; `None` takes it away at once. Also shows
		/// where this PC's own pointer waits while the controller has the cursor.
		pub fn place(&mut self, at: Option<(i32, i32)>) {
			let held = holding();
			if held != self.held {
				self.held = held;
				self.post(HELD, 0, 0);
			}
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

	/// This PC's own hand holds a mouse button.
	pub(super) fn host_presses() -> bool {
		// A release the hook missed (a program running as administrator in front) shows here.
		let down = [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2]
			.into_iter()
			// SAFETY: plain query.
			.any(|key| unsafe { GetAsyncKeyState(i32::from(key.0)) } < 0);
		if !down {
			PRESSED.store(0, Ordering::Release);
			return false;
		}
		if PRESSED.load(Ordering::Acquire) != 0 {
			return true;
		}
		// The hook missed a press: one while the controller holds none and did not lately is
		// this PC's own. One it held back went nowhere.
		if SWALLOWED.load(Ordering::Acquire) != 0
			|| PEER_HELD.load(Ordering::Acquire) != 0
			|| since(&PEER_BUTTON) < PEER_QUIET
		{
			return false;
		}
		if PRESSED.fetch_or(UNSEEN, Ordering::AcqRel) == 0 {
			MISSED.fetch_add(1, Ordering::Relaxed);
		}
		true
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
		SWALLOWED.store(0, Ordering::Release);
	}

	unsafe extern "system" fn procedure(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
		if code == HC_ACTION as i32 {
			// SAFETY: for HC_ACTION, lparam points to an MSLLHOOKSTRUCT valid for this call.
			let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
			// Everything but the controller's input, which the injector marks, is this PC's own
			// hand: also when mouse software replays it and Windows calls it injected.
			if info.dwExtraInfo != INJECTED_MARK {
				if own(wparam.0 as u32, info) {
					return LRESULT(1);
				}
				TOUCHED.store(clock(), Ordering::Release);
			}
		}
		// SAFETY: forwards this call's own arguments down the hook chain.
		unsafe { CallNextHookEx(None, code, wparam, lparam) }
	}

	/// Notes this PC's own buttons; true to hold the event back.
	fn own(message: u32, info: &MSLLHOOKSTRUCT) -> bool {
		let held = holding();
		let button = match message {
			WM_LBUTTONDOWN | WM_LBUTTONUP => 1,
			WM_RBUTTONDOWN | WM_RBUTTONUP => 2,
			WM_MBUTTONDOWN | WM_MBUTTONUP => 4,
			WM_XBUTTONDOWN | WM_XBUTTONUP if (info.mouseData >> 16) as u16 == XBUTTON1 => 8,
			WM_XBUTTONDOWN | WM_XBUTTONUP => 16,
			_ => 0,
		};
		match message {
			WM_MOUSEMOVE if held => {
				let mut at = POINT::default();
				// SAFETY: writes the one point it is given. Before this move, the cursor is where
				// the controller put it: the difference is this PC's own motion.
				if unsafe { GetCursorPos(&mut at) }.is_ok() {
					let (dx, dy) = (info.pt.x - at.x, info.pt.y - at.y);
					let _ = HOME.fetch_update(Ordering::AcqRel, Ordering::Acquire, |home| {
						let (x, y) = unpack(home);
						Some(pack(on_desk(x.saturating_add(dx), y.saturating_add(dy))))
					});
					let drawer = DRAWER.load(Ordering::Acquire);
					// SAFETY: posts plain integers; a thread that is gone just fails it.
					let _ = unsafe { PostThreadMessageW(drawer, HELD, WPARAM(0), LPARAM(0)) };
				}
				true
			}
			WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN => {
				if held {
					SWALLOWED.fetch_or(button, Ordering::AcqRel);
				} else if PRESSED.fetch_or(button, Ordering::AcqRel) & button == 0 {
					SEEN.fetch_add(1, Ordering::Relaxed);
				}
				held
			}
			WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP | WM_XBUTTONUP => {
				PRESSED.fetch_and(!button, Ordering::AcqRel);
				// Up and down go together: a press held back is released held back too.
				SWALLOWED.fetch_and(!button, Ordering::AcqRel) & button != 0
			}
			WM_MOUSEWHEEL | WM_MOUSEHWHEEL => held,
			_ => false,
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
		/// A hidden click-through window holding `shape`, left out of screen captures when
		/// `unseen`.
		fn new(shape: &Shape, unseen: bool) -> Option<Self> {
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
				if unseen {
					let _ = SetWindowDisplayAffinity(window, WDA_EXCLUDEFROMCAPTURE);
				}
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

	/// Leech's pink arrow at this screen's scale.
	fn pink() -> Shape {
		// SAFETY: a screen DC, released at once.
		let dpi = unsafe {
			let screen = GetDC(None);
			let dpi = GetDeviceCaps(Some(screen), LOGPIXELSX);
			ReleaseDC(None, screen);
			dpi
		};
		arrow(dpi.max(96) as f32 / 96.0)
	}

	fn run(ready: &mpsc::SyncSender<Option<u32>>, pictures: &mpsc::Receiver<Shape>) {
		// The controller sees the host's screen already; their own pointer stays out of it.
		let Some(mut layer) = Layer::new(&pink(), true) else {
			let _ = ready.send(None);
			return;
		};
		let mut message = MSG::default();
		// SAFETY: makes this thread's queue before anyone posts to it.
		unsafe {
			let _ = PeekMessageW(&mut message, None, 0, 0, PM_REMOVE);
			let _ = ready.send(Some(GetCurrentThreadId()));
		}
		// This PC's own pointer while the controller has the cursor: in the picture, where the
		// cursor itself would be.
		let mut stand_in: Option<Layer> = None;
		let mut stood: Option<(i32, i32)> = None;
		let mut at: Option<(i32, i32)> = None;
		let mut moved = Instant::now();
		let mut alpha = 0.0_f32;
		let mut shown = false;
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
								&& let Some(next) = Layer::new(&next, true)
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
			// The cursor is away at the controller's pointer and this PC's motion waits; a game
			// that hides the cursor shows no pointer of this PC's either.
			let away = holding()
				&& HOOKED.load(Ordering::Acquire)
				&& !crate::remote_input::cursor_hidden();
			if away {
				let home = unpack(HOME.load(Ordering::Acquire));
				if stand_in.is_none() {
					stand_in = own_pointer().and_then(|shape| Layer::new(&shape, false));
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
			match at {
				Some(point) if alpha > 0.0 => {
					layer.show(point, alpha);
					if !shown || (placed && topped.elapsed() >= TOP_EVERY) {
						layer.top(!shown);
						(shown, topped) = (true, Instant::now());
					}
				}
				_ if shown => {
					layer.hide();
					shown = false;
				}
				_ => {}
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
fn host_presses() -> bool {
	false
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Nudges this PC's cursor two pixels and back through Windows, as the controller and as
	/// mouse software would, and once held back.
	#[cfg(target_os = "windows")]
	#[test]
	#[ignore = "nudges this PC's cursor a few pixels and back"]
	#[allow(unsafe_code)]
	fn this_pcs_own_hand_is_told_from_the_controller_by_the_mark_alone() {
		use crate::remote_input::INJECTED_MARK;
		use windows::Win32::Foundation::POINT;
		use windows::Win32::UI::Input::KeyboardAndMouse::{
			INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput,
		};
		use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
		let nudge = |dx: i32, extra: usize| {
			let input = INPUT {
				r#type: INPUT_MOUSE,
				Anonymous: INPUT_0 {
					mi: MOUSEINPUT {
						dx,
						dwFlags: MOUSEEVENTF_MOVE,
						dwExtraInfo: extra,
						..Default::default()
					},
				},
			};
			// SAFETY: one well-formed input record.
			unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
			std::thread::sleep(Duration::from_millis(80));
		};
		let at = || {
			let mut point = POINT::default();
			// SAFETY: writes the one point it is given.
			unsafe { GetCursorPos(&mut point) }.expect("cursor");
			(point.x, point.y)
		};
		let peer = PeerCursor::start().expect("the hook");
		std::thread::sleep(Duration::from_millis(200));
		TOUCHED.store(0, Ordering::Release);
		nudge(2, INJECTED_MARK);
		nudge(-2, INJECTED_MARK);
		assert!(!host_hand(true), "the controller's motion is theirs");
		nudge(2, 0);
		nudge(-2, 0);
		assert!(host_hand(true), "unmarked motion is this PC's own hand");
		assert!(
			!host_hand(false),
			"on the desktop motion alone takes nothing"
		);
		let start = at();
		hold(start);
		nudge(40, 0);
		let away = unpack(HOME.load(Ordering::Acquire));
		let still = at();
		nudge(-40, 0);
		release();
		drop(peer);
		assert_eq!(
			still, start,
			"held back, this PC's own motion leaves the cursor"
		);
		assert!(away.0 > start.0, "and moves where its pointer waits");
	}

	/// Shows the arrow on this screen for a moment, then this PC's own pointer picture in its
	/// place, then the stand-in of this PC's pointer while held back (this PC's mouse waits
	/// for half a second then). With `LEECH_SHOW_ARROW` set each stays in screenshots for two
	/// seconds.
	#[cfg(target_os = "windows")]
	#[test]
	#[ignore = "draws on this screen and holds this PC's mouse back for a moment"]
	#[allow(unsafe_code)]
	fn the_pointer_shows_where_it_is_put_and_fades_when_it_rests() {
		use windows::Win32::Foundation::{HWND, LPARAM, RECT};
		use windows::Win32::UI::WindowsAndMessaging::{
			EnumThreadWindows, GetWindowRect, IsWindowVisible, SetWindowDisplayAffinity, WDA_NONE,
		};
		use windows::core::BOOL;
		unsafe extern "system" fn each(window: HWND, found: LPARAM) -> BOOL {
			// SAFETY: the pointer passed below, to a live Vec.
			unsafe { (*(found.0 as *mut Vec<HWND>)).push(window) };
			BOOL(1)
		}
		// The thread's visible windows and where they are.
		let shown = |cursor: &PeerCursor| {
			let mut windows: Vec<HWND> = Vec::new();
			// SAFETY: the thread's own windows, a live Vec and stack RECTs.
			unsafe {
				let _ = EnumThreadWindows(
					cursor.thread_id,
					Some(each),
					LPARAM((&raw mut windows) as isize),
				);
				windows
					.into_iter()
					.filter(|window| IsWindowVisible(*window).as_bool())
					.map(|window| {
						let mut rect = RECT::default();
						GetWindowRect(window, &mut rect).expect("its place");
						(window, rect)
					})
					.collect::<Vec<_>>()
			}
		};
		let linger = |window: HWND| {
			if std::env::var_os("LEECH_SHOW_ARROW").is_some() {
				// SAFETY: a live window of the cursor's thread.
				unsafe {
					let _ = SetWindowDisplayAffinity(window, WDA_NONE);
				}
				std::thread::sleep(Duration::from_secs(2));
			}
		};
		let mut cursor = PeerCursor::start().expect("the pointer's window opens");
		let place = (400, 300);
		cursor.place(Some(place));
		std::thread::sleep(Duration::from_millis(300));
		let [(window, rect)] = shown(&cursor)[..] else {
			panic!("one pointer shows");
		};
		let pink = arrow(1.0);
		assert!(rect.right - rect.left >= pink.width as i32);
		let tip = (rect.right - rect.left) * pink.hot.0 as i32 / pink.width as i32;
		assert!((rect.left + tip - place.0).abs() <= 1 && (rect.top + tip - place.1).abs() <= 1);
		linger(window);
		// This PC's own pointer picture takes its place, its point where the arrow's was.
		let own = own_pointer().expect("this PC's pointer");
		cursor.reshape(own.clone());
		cursor.place(Some((401, 300)));
		std::thread::sleep(Duration::from_millis(300));
		let [(window, rect)] = shown(&cursor)[..] else {
			panic!("one pointer shows");
		};
		let corner = |at: (i32, i32)| (at.0 - own.hot.0 as i32, at.1 - own.hot.1 as i32);
		assert_eq!((rect.left, rect.top), corner((401, 300)));
		assert_eq!(rect.right - rect.left, own.width as i32);
		linger(window);
		// Held back, this PC's own pointer shows where it waits, and goes with the hold.
		hold((480, 300));
		cursor.place(Some((402, 300)));
		std::thread::sleep(Duration::from_millis(300));
		let windows = shown(&cursor);
		let stand_in = windows
			.iter()
			.find(|(_, rect)| (rect.left, rect.top) == corner((480, 300)))
			.expect("the stand-in shows");
		assert_eq!(windows.len(), 2);
		let stand_in = stand_in.0;
		std::thread::sleep(Duration::from_millis(200));
		// Where this PC's own hand moved it meanwhile, if it did.
		release();
		cursor.place(Some((401, 300)));
		std::thread::sleep(Duration::from_millis(100));
		// SAFETY: a live window of the cursor's thread.
		assert!(!unsafe { IsWindowVisible(stand_in) }.as_bool());
		std::thread::sleep(IDLE + Duration::from_millis(600));
		assert!(shown(&cursor).is_empty());
		drop(cursor);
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
