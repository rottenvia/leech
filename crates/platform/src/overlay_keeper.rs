//! Keeps Leech's overlay windows above whatever came up since, such as a game that went
//! fullscreen after them, and lets the pointer reach only the parts of one that take clicks.
//! Both are work for a thread of its own: the interface may be minimized and not running. It
//! only moves Leech's own windows and never gives them the keyboard. A game in true exclusive
//! fullscreen shows nothing but itself; Leech does not hook into games to change that.
#![allow(unsafe_code)]

/// What the interface wants kept, as of its last frame.
#[derive(Clone, Default, PartialEq, Debug)]
pub struct Wanted {
	/// Titles of this program's windows that stay above everything.
	pub above: Vec<&'static str>,
	/// The title of a click-through window, and the parts of it that take clicks while the
	/// pointer is over them: left, top, right and bottom in its own physical pixels.
	pub parts: Option<(&'static str, Vec<[i32; 4]>)>,
}

/// Whether the window should take clicks now. The pointer brings them along, never a button:
/// one pressed elsewhere stays with what it was pressed on, and one pressed here stays here.
/// `pointer` is `None` while a game hides it.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn takes(pointer: Option<(i32, i32)>, parts: &[[i32; 4]], pressed: bool, taking: bool) -> bool {
	let Some((x, y)) = pointer else {
		return false;
	};
	let over = parts.iter().any(|[left, top, right, bottom]| {
		(*left..*right).contains(&x) && (*top..*bottom).contains(&y)
	});
	if taking {
		over || pressed
	} else {
		over && !pressed
	}
}

#[cfg(target_os = "windows")]
pub use native::Keeper;

#[cfg(target_os = "windows")]
mod native {
	use super::{Wanted, takes};
	use crate::overlay_window::{TAKING, find};
	use std::sync::atomic::{AtomicBool, Ordering};
	use std::sync::{Arc, Mutex, PoisonError};
	use std::time::{Duration, Instant};
	use windows::Win32::Foundation::{HWND, RECT};
	use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
	use windows::Win32::System::Threading::GetCurrentProcessId;
	use windows::Win32::UI::Input::KeyboardAndMouse::{
		GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON,
	};
	use windows::Win32::UI::Shell::{QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState};
	use windows::Win32::UI::WindowsAndMessaging::{
		CURSOR_SHOWING, CURSORINFO, GW_HWNDPREV, GWL_EXSTYLE, GetCursorInfo, GetWindow,
		GetWindowLongW, GetWindowRect, GetWindowThreadProcessId, HWND_TOPMOST, IsWindowVisible,
		SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE,
		SetWindowLongW, SetWindowPos, WS_EX_TRANSPARENT,
	};

	/// How often it looks for something above the windows, and for exclusive fullscreen.
	const LOOK: Duration = Duration::from_millis(250);
	const ASK_SHELL: Duration = Duration::from_secs(2);
	/// How often it looks at the pointer: near a part that takes clicks, and elsewhere.
	const NEAR: Duration = Duration::from_millis(10);
	const FAR: Duration = Duration::from_millis(60);
	const NEAR_PIXELS: i32 = 250;
	/// Raised this often over the same window in vain (the Start menu, another program that
	/// insists), it rests for a while.
	const TRIES: u8 = 3;
	const REST: Duration = Duration::from_secs(5);

	#[derive(Default)]
	struct Shared {
		wanted: Mutex<Wanted>,
		stop: AtomicBool,
		exclusive: AtomicBool,
	}

	/// Runs until dropped.
	pub struct Keeper(Arc<Shared>);

	impl Keeper {
		pub fn start() -> Option<Self> {
			let shared = Arc::new(Shared::default());
			let worker = shared.clone();
			std::thread::Builder::new()
				.name("overlay-keeper".into())
				.spawn(move || run(&worker))
				.ok()?;
			Some(Self(shared))
		}

		pub fn want(&self, wanted: Wanted) {
			let mut held = self.0.wanted.lock().unwrap_or_else(PoisonError::into_inner);
			if *held != wanted {
				*held = wanted;
			}
		}

		/// A game has the screen in Direct3D fullscreen, where other windows may not show.
		pub fn exclusive(&self) -> bool {
			self.0.exclusive.load(Ordering::Relaxed)
		}
	}

	impl Drop for Keeper {
		fn drop(&mut self) {
			// It ends by itself. Waiting here could wait for a message this thread has to answer.
			self.0.stop.store(true, Ordering::Release);
		}
	}

	/// One window that stays above.
	struct Kept {
		title: &'static str,
		over: isize,
		tries: u8,
		rests: Option<Instant>,
	}

	fn run(shared: &Shared) {
		let mut kept: Vec<Kept> = Vec::new();
		let (mut look, mut ask) = (Instant::now(), Instant::now());
		let mut clicks: Option<HWND> = None;
		while !shared.stop.load(Ordering::Acquire) {
			let wanted = shared
				.wanted
				.lock()
				.unwrap_or_else(PoisonError::into_inner)
				.clone();
			let now = Instant::now();
			if now >= look {
				look = now + LOOK;
				kept.retain(|kept| wanted.above.contains(&kept.title));
				for title in &wanted.above {
					if !kept.iter().any(|kept| kept.title == *title) {
						kept.push(Kept {
							title,
							over: 0,
							tries: 0,
							rests: None,
						});
					}
				}
				for kept in &mut kept {
					keep(kept, now);
				}
				clicks = wanted.parts.as_ref().and_then(|(title, _)| find(title));
			}
			if now >= ask {
				ask = now + ASK_SHELL;
				// SAFETY: a query without arguments.
				let state = unsafe { SHQueryUserNotificationState() };
				let exclusive = state.is_ok_and(|state| state == QUNS_RUNNING_D3D_FULL_SCREEN);
				shared.exclusive.store(exclusive, Ordering::Relaxed);
			}
			let near = match (&wanted.parts, clicks) {
				(Some((_, parts)), Some(window)) => point(window, parts),
				_ => {
					TAKING.store(0, Ordering::Release);
					false
				}
			};
			std::thread::sleep(match &wanted.parts {
				Some((_, parts)) if !parts.is_empty() => {
					if near {
						NEAR
					} else {
						FAR
					}
				}
				_ => LOOK,
			});
		}
		TAKING.store(0, Ordering::Release);
		if let Some(window) = clicks {
			click_through(window, true);
		}
	}

	fn keep(kept: &mut Kept, now: Instant) {
		if kept.rests.is_some_and(|until| now < until) {
			return;
		}
		// SAFETY: a query without arguments.
		let own = unsafe { GetCurrentProcessId() };
		let Some((window, above)) =
			find(kept.title).and_then(|window| Some((window, cover(window, own)?)))
		else {
			(kept.over, kept.tries, kept.rests) = (0, 0, None);
			return;
		};
		if kept.over != above.0 as isize {
			(kept.over, kept.tries) = (above.0 as isize, 0);
		}
		if kept.tries == TRIES {
			(kept.tries, kept.rests) = (0, Some(now + REST));
			return;
		}
		kept.tries += 1;
		raise(window);
	}

	/// Puts `window` above every other one, without giving it the keyboard.
	pub(super) fn raise(window: HWND) {
		let flags =
			SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_ASYNCWINDOWPOS;
		// SAFETY: a window of this process, or one the call refuses.
		let _ = unsafe { SetWindowPos(window, Some(HWND_TOPMOST), 0, 0, 0, 0, flags) };
	}

	/// The window of another program that lies over part of `window`, if any. Ones that let
	/// clicks through are overlays themselves and hide nothing.
	pub(super) fn cover(window: HWND, own: u32) -> Option<HWND> {
		// SAFETY: queries about windows by handles that are valid or refused by each call.
		unsafe {
			let mut at = RECT::default();
			GetWindowRect(window, &mut at).ok()?;
			if !IsWindowVisible(window).as_bool() {
				return None;
			}
			let mut above = window;
			// Few windows are ever above a topmost one; the bound only stops a changing list.
			for _ in 0..256 {
				above = GetWindow(above, GW_HWNDPREV).ok()?;
				let mut over = RECT::default();
				if !IsWindowVisible(above).as_bool()
					|| GetWindowRect(above, &mut over).is_err()
					|| over.left >= at.right
					|| over.right <= at.left
					|| over.top >= at.bottom
					|| over.bottom <= at.top
					|| GetWindowLongW(above, GWL_EXSTYLE) as u32 & WS_EX_TRANSPARENT.0 != 0
				{
					continue;
				}
				let mut process = 0;
				GetWindowThreadProcessId(above, Some(&mut process));
				let mut cloaked = 0u32;
				let _ = DwmGetWindowAttribute(above, DWMWA_CLOAKED, (&raw mut cloaked).cast(), 4);
				if process != own && cloaked == 0 {
					return Some(above);
				}
			}
			None
		}
	}

	/// Lets the pointer reach `window` while it is over one of its `parts`. True when it is
	/// close to them, so the next look has to come soon.
	fn point(window: HWND, parts: &[[i32; 4]]) -> bool {
		let mut at = RECT::default();
		let mut cursor = CURSORINFO {
			cbSize: size_of::<CURSORINFO>() as u32,
			..Default::default()
		};
		// SAFETY: queries into stack structs; cbSize is set as GetCursorInfo requires.
		let (known, pressed) = unsafe {
			(
				GetCursorInfo(&mut cursor).is_ok() && GetWindowRect(window, &mut at).is_ok(),
				[VK_LBUTTON, VK_RBUTTON, VK_MBUTTON]
					.iter()
					.any(|key| GetAsyncKeyState(i32::from(key.0)) < 0),
			)
		};
		// A game that shows no pointer keeps every click.
		let shown = known && cursor.flags == CURSOR_SHOWING && !cursor.hCursor.is_invalid();
		let pointer = shown.then_some((
			cursor.ptScreenPos.x - at.left,
			cursor.ptScreenPos.y - at.top,
		));
		let was = TAKING.load(Ordering::Acquire) == window.0 as isize;
		let taking = takes(pointer, parts, pressed, was);
		TAKING.store(
			if taking { window.0 as isize } else { 0 },
			Ordering::Release,
		);
		click_through(window, !taking);
		pointer.is_some_and(|(x, y)| {
			parts.iter().any(|[left, top, right, bottom]| {
				(left - NEAR_PIXELS..right + NEAR_PIXELS).contains(&x)
					&& (top - NEAR_PIXELS..bottom + NEAR_PIXELS).contains(&y)
			})
		})
	}

	/// Whether clicks go through `window`, changed only when they do otherwise.
	pub(super) fn click_through(window: HWND, through: bool) {
		// SAFETY: the styles of a window of this process, or one the calls refuse.
		unsafe {
			let now = GetWindowLongW(window, GWL_EXSTYLE) as u32;
			let style = if through {
				now | WS_EX_TRANSPARENT.0
			} else {
				now & !WS_EX_TRANSPARENT.0
			};
			if now != 0 && style != now {
				SetWindowLongW(window, GWL_EXSTYLE, style as i32);
			}
		}
	}
}

#[cfg(not(target_os = "windows"))]
pub struct Keeper;

#[cfg(not(target_os = "windows"))]
impl Keeper {
	pub fn start() -> Option<Self> {
		None
	}
	pub fn want(&self, _wanted: Wanted) {}
	pub fn exclusive(&self) -> bool {
		false
	}
}

#[cfg(test)]
mod tests {
	use super::takes;

	#[test]
	fn only_a_pointer_over_a_part_takes_clicks() {
		let parts = [[0, 100, 50, 150], [0, 150, 12, 180]];
		let face = Some((20, 120));
		assert!(takes(face, &parts, false, false));
		assert!(!takes(Some((20, 160)), &parts, false, false));
		assert!(takes(Some((5, 160)), &parts, false, false));
		assert!(!takes(Some((50, 120)), &parts, false, false));
		// A drag that began in the game stays the game's; one that began here stays here.
		assert!(!takes(face, &parts, true, false));
		assert!(takes(Some((300, 120)), &parts, true, true));
		assert!(!takes(Some((300, 120)), &parts, false, true));
		// Hidden by a game, even mid-press.
		assert!(!takes(None, &parts, true, true));
	}

	#[cfg(target_os = "windows")]
	#[test]
	fn an_overlay_comes_back_above_a_window_made_after_it() {
		use super::native::{click_through, cover, raise};
		use windows::Win32::Foundation::{HWND, POINT};
		use windows::Win32::UI::WindowsAndMessaging::{
			CreateWindowExW, DestroyWindow, GetForegroundWindow, SW_SHOWNOACTIVATE, ShowWindow,
			WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
			WS_POPUP, WindowFromPoint,
		};
		use windows::core::w;
		// SAFETY: windows of this test's own, far off every monitor and destroyed at the end.
		unsafe {
			let bare = WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
			let make = |extended, x| {
				let window = CreateWindowExW(
					extended,
					w!("BUTTON"),
					w!("Leech keeper test"),
					WS_POPUP,
					x,
					-9000,
					60,
					200,
					None,
					None,
					None,
					None,
				)
				.unwrap();
				let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
				window
			};
			let front = GetForegroundWindow();
			let overlay = make(bare | WS_EX_LAYERED | WS_EX_TRANSPARENT, -9000);
			// No program has the number 0, so this test's own windows count as another's.
			assert_eq!(cover(overlay, 0), None);
			let beside = make(bare, -8900);
			assert_eq!(cover(overlay, 0), None, "it covers nothing of the overlay");
			let game = make(bare, -9030);
			assert_eq!(cover(overlay, 0), Some(game));
			assert_eq!(cover(overlay, std::process::id()), None);
			raise(overlay);
			assert_eq!(cover(overlay, 0), None);
			assert_eq!(
				cover(game, 0),
				None,
				"a click-through window covers nothing"
			);
			assert_eq!(
				GetForegroundWindow(),
				front,
				"the keyboard stays where it was"
			);
			// Clicks at one point both cover: the game's, until the overlay takes them.
			let at = |window: HWND| WindowFromPoint(POINT { x: -8990, y: -8900 }) == window;
			assert!(at(game));
			click_through(overlay, false);
			assert!(at(overlay));
			click_through(overlay, true);
			assert!(at(game));
			for window in [overlay, beside, game] {
				DestroyWindow(window).unwrap();
			}
		}
	}
}
