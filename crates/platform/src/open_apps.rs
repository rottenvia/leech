//! The apps with a window open here, by the names their makers gave them. A window's title says
//! what is open in it (a page, a chat, a file), so nobody else is told that.
#![allow(unsafe_code)]

/// The app `window` belongs to; `None` for one that Alt+Tab leaves out too, a minimized one,
/// Leech's own and the desktop itself.
#[cfg(target_os = "windows")]
pub fn app_of(window: u64) -> Option<String> {
	use windows::Win32::Foundation::{CloseHandle, HWND};
	use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
	use windows::Win32::System::Threading::{
		GetCurrentProcessId, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
		QueryFullProcessImageNameW,
	};
	use windows::Win32::UI::WindowsAndMessaging::{
		GW_OWNER, GWL_EXSTYLE, GetClassNameW, GetWindow, GetWindowLongPtrW, GetWindowTextW,
		GetWindowThreadProcessId, IsIconic, IsWindowVisible, WS_EX_APPWINDOW, WS_EX_NOACTIVATE,
		WS_EX_TOOLWINDOW,
	};
	use windows::core::PWSTR;
	let window = HWND(usize::try_from(window).ok()? as *mut _);
	let mut path = [0_u16; 1024];
	let mut text = [0_u16; 256];
	// SAFETY: queries by a handle that is valid or refused by each call, into buffers of the
	// lengths given; the process handle opened here is closed here.
	let (path, title) = unsafe {
		let mut cloaked = 0_u32;
		let _ = DwmGetWindowAttribute(window, DWMWA_CLOAKED, (&raw mut cloaked).cast(), 4);
		let style = GetWindowLongPtrW(window, GWL_EXSTYLE) as u32;
		let owned = GetWindow(window, GW_OWNER).is_ok_and(|owner| !owner.is_invalid());
		if !IsWindowVisible(window).as_bool()
			|| IsIconic(window).as_bool()
			|| cloaked != 0
			|| style & WS_EX_TOOLWINDOW.0 != 0
			|| style & WS_EX_APPWINDOW.0 == 0 && (owned || style & WS_EX_NOACTIVATE.0 != 0)
		{
			return None;
		}
		let class = GetClassNameW(window, &mut text);
		if ["Progman", "WorkerW"].contains(&&*String::from_utf16_lossy(&text[..class as usize])) {
			return None;
		}
		let mut process = 0;
		GetWindowThreadProcessId(window, Some(&mut process));
		if process == 0 || process == GetCurrentProcessId() {
			return None;
		}
		let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process).ok()?;
		let mut length = path.len() as u32;
		let named = QueryFullProcessImageNameW(
			handle,
			PROCESS_NAME_WIN32,
			PWSTR(path.as_mut_ptr()),
			&mut length,
		);
		let _ = CloseHandle(handle);
		named.ok()?;
		let title = GetWindowTextW(window, &mut text);
		(
			String::from_utf16_lossy(&path[..length as usize]),
			String::from_utf16_lossy(&text[..title as usize]),
		)
	};
	let file = std::path::Path::new(&path).file_stem()?.to_str()?;
	Some(named(file, &title, || described(&path)))
}

#[cfg(not(target_os = "windows"))]
pub fn app_of(_window: u64) -> Option<String> {
	None
}

/// The name for a window of the program `file`, whose own description is `described`.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn named(file: &str, title: &str, described: impl FnOnce() -> Option<String>) -> String {
	// These run other people's apps, whose name is only in the title: after what is open in it
	// for Windows' own, before it for the rest.
	let title = match file.to_ascii_lowercase().as_str() {
		"applicationframehost" => title.rsplit(" - ").next(),
		"java" | "javaw" | "python" | "pythonw" => title.split(" - ").next(),
		_ => None,
	};
	title
		.map(str::trim)
		.filter(|title| !title.is_empty())
		.map(str::to_owned)
		.or_else(described)
		.unwrap_or_else(|| file.to_owned())
}

/// What the program says it is: its description, or the product it belongs to.
#[cfg(target_os = "windows")]
fn described(path: &str) -> Option<String> {
	use windows::Win32::Storage::FileSystem::{
		GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
	};
	use windows::core::HSTRING;
	let path = HSTRING::from(path);
	// SAFETY: the block is as large as Windows asked for, and every value is read through the
	// pointer and length Windows gives for it, inside that block.
	unsafe {
		let size = GetFileVersionInfoSizeW(&path, None);
		if size == 0 {
			return None;
		}
		let mut block = vec![0_u8; size as usize];
		GetFileVersionInfoW(&path, None, size, block.as_mut_ptr().cast()).ok()?;
		let value = |name: &str| {
			let mut at = std::ptr::null_mut();
			let mut length = 0;
			VerQueryValueW(
				block.as_ptr().cast(),
				&HSTRING::from(name),
				&mut at,
				&mut length,
			)
			.as_bool()
			.then_some((at, length as usize))
			.filter(|(at, length)| !at.is_null() && *length > 0)
		};
		// The language and code page of its first table.
		let (table, length) = value(r"\VarFileInfo\Translation")?;
		if length < 4 {
			return None;
		}
		let [language, page] = table.cast::<[u16; 2]>().read_unaligned();
		["FileDescription", "ProductName"].iter().find_map(|name| {
			let (at, length) = value(&format!(r"\StringFileInfo\{language:04x}{page:04x}\{name}"))?;
			let text = std::slice::from_raw_parts(at.cast::<u16>(), length);
			let text = String::from_utf16_lossy(text);
			let text = text.trim_end_matches('\0').trim();
			(!text.is_empty()).then(|| text.to_owned())
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_name_never_tells_what_is_open_in_the_window() {
		let described = || Some("Google Chrome".to_owned());
		assert_eq!(
			named("chrome", "My bank - Google Chrome", described),
			"Google Chrome"
		);
		assert_eq!(named("cs2", "Counter-Strike 2", || None), "cs2");
		let host = || Some("Application Frame Host".to_owned());
		assert_eq!(
			named("ApplicationFrameHost", "holiday.jpg - Photos", host),
			"Photos"
		);
		assert_eq!(
			named("javaw", "Minecraft 1.21 - Singleplayer", host),
			"Minecraft 1.21"
		);
		assert_eq!(named("javaw", " ", || Some("OpenJDK".into())), "OpenJDK");
	}

	#[cfg(target_os = "windows")]
	#[test]
	fn programs_say_what_they_are() {
		let windows = std::env::var("SystemRoot").unwrap();
		let name = described(&format!(r"{windows}\explorer.exe")).unwrap();
		assert!(
			!name.is_empty() && !name.contains('\0') && !name.contains(".exe"),
			"{name}"
		);
		assert_eq!(described(r"C:\nothing\there.exe"), None);
		assert_eq!(app_of(0), None);
	}
}
