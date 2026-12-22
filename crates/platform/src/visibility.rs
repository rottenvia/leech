//! Whether a picture in one of Leech's own windows can be seen on the screen, or something
//! else covers it. Windows only; elsewhere nothing is known.
#![allow(unsafe_code)]

/// A picture in a window of this program.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Shown {
	pub window: isize,
	/// Left, top, right and bottom in the window's own physical pixels; `None` is all of it.
	pub part: Option<[i32; 4]>,
}

/// Points looked at, as many across as down, and how many of them have to show: a picture
/// with only a corner left counts as covered.
#[cfg(target_os = "windows")]
const ACROSS: i32 = 4;
#[cfg(target_os = "windows")]
const ENOUGH: usize = 3;

/// Whether the picture shows. Its window has to be up, and enough of the picture's points have
/// to belong to it: neither another program nor the edge of the screen may have them. Windows
/// that let clicks through, such as overlays, cover nothing.
#[cfg(target_os = "windows")]
pub fn seen(shown: Shown) -> bool {
	use windows::Win32::Foundation::{HWND, POINT, RECT};
	use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
	use windows::Win32::Graphics::Gdi::ClientToScreen;
	use windows::Win32::UI::WindowsAndMessaging::{
		GA_ROOT, GetAncestor, GetClientRect, IsIconic, IsWindowVisible, WindowFromPoint,
	};
	let window = HWND(shown.window as *mut _);
	// SAFETY: queries by a handle that is valid or refused by each call, into stack structs.
	unsafe {
		if !IsWindowVisible(window).as_bool() || IsIconic(window).as_bool() {
			return false;
		}
		let mut cloaked = 0u32;
		let _ = DwmGetWindowAttribute(window, DWMWA_CLOAKED, (&raw mut cloaked).cast(), 4);
		let mut client = RECT::default();
		let mut origin = POINT::default();
		if cloaked != 0
			|| GetClientRect(window, &mut client).is_err()
			|| !ClientToScreen(window, &mut origin).as_bool()
		{
			return false;
		}
		let [left, top, right, bottom] =
			shown
				.part
				.unwrap_or([client.left, client.top, client.right, client.bottom]);
		if right - left < ACROSS || bottom - top < ACROSS {
			return false;
		}
		let middle =
			|from: i32, to: i32, step: i32| from + (to - from) * (step * 2 + 1) / (ACROSS * 2);
		let points = (0..ACROSS * ACROSS).filter(|index| {
			let at = POINT {
				x: origin.x + middle(left, right, index % ACROSS),
				y: origin.y + middle(top, bottom, index / ACROSS),
			};
			GetAncestor(WindowFromPoint(at), GA_ROOT) == window
		});
		points.take(ENOUGH).count() == ENOUGH
	}
}

/// The window of this program with this title.
#[cfg(target_os = "windows")]
pub fn window(title: &str) -> Option<isize> {
	crate::overlay_window::find(title).map(|window| window.0 as isize)
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
	use super::{Shown, seen};
	use windows::Win32::UI::WindowsAndMessaging::{
		CreateWindowExW, DestroyWindow, HWND_TOPMOST, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
		SetWindowPos, ShowWindow, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
		WS_EX_TRANSPARENT, WS_POPUP,
	};
	use windows::core::w;

	#[test]
	fn a_picture_is_seen_until_something_covers_most_of_it() {
		// SAFETY: windows of this test's own, far off every monitor and destroyed at the end.
		unsafe {
			let bare = WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
			let make = |extended| {
				let window = CreateWindowExW(
					extended,
					w!("BUTTON"),
					w!("Leech visibility test"),
					WS_POPUP,
					-7000,
					-7000,
					400,
					300,
					None,
					None,
					None,
					None,
				)
				.unwrap();
				let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
				window
			};
			let leech = make(bare);
			let whole = Shown {
				window: leech.0 as isize,
				part: None,
			};
			let corner = Shown {
				part: Some([0, 0, 100, 75]),
				..whole
			};
			assert!(seen(whole) && seen(corner));
			let overlay = make(bare | WS_EX_LAYERED | WS_EX_TRANSPARENT);
			assert!(seen(whole), "an overlay covers nothing");
			let game = make(bare);
			assert!(!seen(whole) && !seen(corner));
			// Half of it out again: the picture shows, its corner does not.
			let to = |x| {
				SetWindowPos(game, Some(HWND_TOPMOST), x, -7000, 400, 300, SWP_NOACTIVATE).unwrap();
			};
			to(-7200);
			assert!(seen(whole) && !seen(corner));
			to(-7040);
			assert!(!seen(whole), "a strip at the edge is not watching");
			to(-6000);
			assert!(seen(whole));
			let _ = ShowWindow(leech, SW_HIDE);
			assert!(!seen(whole));
			for window in [leech, overlay, game] {
				DestroyWindow(window).unwrap();
			}
			assert!(!seen(whole));
		}
	}
}
