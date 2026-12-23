//! What the window toolkit cannot do for Leech's own see-through windows, found by their title.
#![allow(unsafe_code)]

/// The overlay that takes clicks right now, as its handle; see [`crate::overlay_keeper`]. Every
/// other one that lets them through keeps doing so.
#[cfg(target_os = "windows")]
pub(crate) static TAKING: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// This program's window `title`. A second Leech may have one of the same name.
#[cfg(target_os = "windows")]
pub(crate) fn find(title: &str) -> Option<windows::Win32::Foundation::HWND> {
	use windows::Win32::Foundation::HWND;
	use windows::Win32::System::Threading::GetCurrentProcessId;
	use windows::Win32::UI::WindowsAndMessaging::{FindWindowExW, GetWindowThreadProcessId};
	let title = windows::core::HSTRING::from(title);
	let mut window = HWND::default();
	loop {
		// SAFETY: queries only; a handle that went away in between is refused.
		unsafe {
			window = FindWindowExW(None, Some(window), None, &title).ok()?;
			let mut process = 0;
			GetWindowThreadProcessId(window, Some(&mut process));
			if process == GetCurrentProcessId() {
				return Some(window);
			}
		}
	}
}

/// Finishes this program's window `title`, made hidden, and shows it: a bare overlay that never
/// takes the keyboard and that Alt+Tab does not list. Clicks go `through` it when asked: the
/// toolkit can do that too, but keeps the styles of a framed window, around which Windows then
/// paints an old title bar. Puts it exactly over `place` (left, top, width and height in
/// physical pixels), wherever the toolkit made it, and leaves it out of every screen capture
/// when `private`. Does nothing while there is no such window; the toolkit may undo it, so call
/// this while it is wanted. It is on screen from the second call on: until then Windows may show
/// its own white in it.
#[cfg(target_os = "windows")]
pub fn prepare(title: &str, place: Option<[i32; 4]>, through: bool, private: bool) {
	use windows::Win32::Foundation::RECT;
	use windows::Win32::Graphics::Dwm::{
		DWM_CLOAKED_APP, DWMWA_CLOAK, DWMWA_CLOAKED, DwmGetWindowAttribute, DwmSetWindowAttribute,
	};
	use windows::Win32::Graphics::Gdi::{
		BLACKNESS, CLR_INVALID, GdiFlush, GetPixel, GetWindowDC, PatBlt, ReleaseDC,
	};
	use windows::Win32::UI::WindowsAndMessaging::{
		GWL_EXSTYLE, GWL_STYLE, GetWindowDisplayAffinity, GetWindowLongW, GetWindowRect,
		IsWindowVisible, SW_SHOWNOACTIVATE, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
		SWP_NOSIZE, SWP_NOZORDER, SetWindowDisplayAffinity, SetWindowLongW, SetWindowPos,
		ShowWindow, WDA_EXCLUDEFROMCAPTURE, WS_CAPTION, WS_EX_APPWINDOW, WS_EX_LAYERED,
		WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_EX_WINDOWEDGE, WS_MAXIMIZEBOX,
		WS_MINIMIZEBOX, WS_POPUP, WS_SYSMENU, WS_THICKFRAME,
	};
	let frame = WS_CAPTION | WS_SYSMENU | WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX;
	let Some(window) = find(title) else {
		return;
	};
	let mut overlay = WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
	if through {
		overlay |= WS_EX_LAYERED;
		if TAKING.load(std::sync::atomic::Ordering::Acquire) != window.0 as isize {
			overlay |= WS_EX_TRANSPARENT;
		}
	}
	let listed = WS_EX_APPWINDOW | WS_EX_WINDOWEDGE;
	// SAFETY: queries and changes to a window of this process only, by a handle that is either
	// valid or refused by each call.
	unsafe {
		let mut changed = false;
		for (which, without, with) in [
			(GWL_STYLE, frame.0, WS_POPUP.0),
			(GWL_EXSTYLE, listed.0, overlay.0),
		] {
			let now = GetWindowLongW(window, which) as u32;
			let bare = now & !without | with;
			if bare != now {
				SetWindowLongW(window, which, bare as i32);
				changed = true;
			}
		}
		if changed {
			let keep = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER;
			let _ = SetWindowPos(window, None, 0, 0, 0, 0, keep | SWP_FRAMECHANGED);
		}
		let mut affinity = 0;
		if private
			&& GetWindowDisplayAffinity(window, &mut affinity).is_ok()
			&& affinity != WDA_EXCLUDEFROMCAPTURE.0
		{
			let _ = SetWindowDisplayAffinity(window, WDA_EXCLUDEFROMCAPTURE);
		}
		let mut at = RECT::default();
		if let Some([left, top, width, height]) = place
			&& GetWindowRect(window, &mut at).is_ok()
			&& [at.left, at.top, at.right, at.bottom] != [left, top, left + width, top + height]
		{
			let flags = SWP_NOACTIVATE | SWP_NOZORDER;
			let _ = SetWindowPos(window, None, left, top, width, height, flags);
		}
		let cloak = |on: i32| {
			let _ = DwmSetWindowAttribute(window, DWMWA_CLOAK, (&raw const on).cast(), 4);
		};
		let mut cloaked = 0u32;
		let seen = DwmGetWindowAttribute(window, DWMWA_CLOAKED, (&raw mut cloaked).cast(), 4);
		let opening = !IsWindowVisible(window).as_bool();
		if opening {
			cloak(1);
			let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
			client_core::journal::note("overlay", format!("{title} shown"));
		}
		// What Windows painted into it along the way would shine through the toolkit's own
		// picture. Nothing else paints there: anything but black is left of that.
		let canvas = GetWindowDC(Some(window));
		if GetWindowRect(window, &mut at).is_ok() {
			let (width, height) = (at.right - at.left, at.bottom - at.top);
			let edges = [(width / 2, 8), (3, height / 2), (width / 2, height / 2)];
			if edges
				.iter()
				.any(|(x, y)| ![0, CLR_INVALID].contains(&GetPixel(canvas, *x, *y).0))
			{
				let _ = PatBlt(canvas, 0, 0, width, height, BLACKNESS);
				let _ = GdiFlush();
			}
		}
		ReleaseDC(Some(window), canvas);
		if !opening && seen.is_ok() && cloaked & DWM_CLOAKED_APP != 0 {
			cloak(0);
		}
	}
}

#[cfg(not(target_os = "windows"))]
pub fn prepare(_title: &str, _place: Option<[i32; 4]>, _through: bool, _private: bool) {}

#[cfg(all(test, target_os = "windows"))]
mod tests {
	use super::prepare;
	use windows::Win32::Foundation::RECT;
	use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
	use windows::Win32::UI::WindowsAndMessaging::{
		CreateWindowExW, DestroyWindow, GWL_EXSTYLE, GWL_STYLE, GetWindowDisplayAffinity,
		GetWindowLongW, GetWindowRect, WDA_EXCLUDEFROMCAPTURE, WS_CAPTION, WS_EX_APPWINDOW,
		WS_EX_TRANSPARENT, WS_POPUP,
	};
	use windows::core::{HSTRING, w};

	#[test]
	fn an_overlay_is_bare_in_place_and_kept_out_of_captures() {
		let title = format!("Leech overlay test {}", std::process::id());
		prepare(&title, Some([0, 0, 1, 1]), true, true);
		// SAFETY: a hidden window of this test's own, destroyed at the end.
		unsafe {
			let window = CreateWindowExW(
				WS_EX_APPWINDOW,
				w!("STATIC"),
				&HSTRING::from(&title),
				WS_POPUP | WS_CAPTION,
				-5000,
				-5000,
				40,
				30,
				None,
				None,
				None,
				None,
			)
			.unwrap();
			let hidden = || {
				let mut cloaked = 0u32;
				let out = (&raw mut cloaked).cast();
				DwmGetWindowAttribute(window, DWMWA_CLOAKED, out, 4).unwrap();
				cloaked != 0
			};
			prepare(&title, Some([-6000, -5000, 120, 90]), true, true);
			assert!(hidden());
			prepare(&title, Some([-6000, -5000, 120, 90]), true, true);
			assert!(!hidden());
			let (mut at, mut affinity) = (RECT::default(), 0);
			GetWindowRect(window, &mut at).unwrap();
			let excluded = GetWindowDisplayAffinity(window, &mut affinity);
			let style = GetWindowLongW(window, GWL_STYLE) as u32;
			let extended = GetWindowLongW(window, GWL_EXSTYLE) as u32;
			DestroyWindow(window).unwrap();
			assert_eq!(style & WS_CAPTION.0, 0);
			assert_eq!(
				extended & (WS_EX_APPWINDOW | WS_EX_TRANSPARENT).0,
				WS_EX_TRANSPARENT.0
			);
			assert_eq!(
				[at.left, at.top, at.right, at.bottom],
				[-6000, -5000, -5880, -4910]
			);
			excluded.unwrap();
			assert_eq!(affinity, WDA_EXCLUDEFROMCAPTURE.0);
		}
	}
}
