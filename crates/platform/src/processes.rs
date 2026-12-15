//! Read-only enumeration of this user's running executable paths for local game detection.
//! Never inspects another user's processes, memory, arguments, environment or open files.

/// Bounds both the syscall/parse work and the memory a hostile process table can force.
pub const MAX_PROCESSES: usize = 4096;
const MAX_PATH: usize = 512;

/// Executable paths of the processes visible to this user, in no particular order.
/// A partial list is normal: processes exit while the table is read.
pub fn running() -> std::io::Result<Vec<String>> {
	native::running()
}

fn accept(path: &str, into: &mut Vec<String>) {
	let path = path.trim();
	if path.is_empty()
		|| path.len() > MAX_PATH
		|| path.chars().any(char::is_control)
		|| into.len() >= MAX_PROCESSES
	{
		return;
	}
	into.push(path.to_owned());
}

#[cfg(any(target_os = "linux", test))]
fn accept_cmdline(reader: impl std::io::Read, into: &mut Vec<String>) -> std::io::Result<()> {
	use std::io::Read;

	// One extra byte distinguishes an overlong argv[0] from an exactly bounded path.
	let mut bytes = Vec::with_capacity(MAX_PATH + 1);
	reader.take((MAX_PATH + 1) as u64).read_to_end(&mut bytes)?;
	if let Some(first) = bytes.split(|byte| *byte == 0).next()
		&& first.len() <= MAX_PATH
		&& let Ok(first) = std::str::from_utf8(first)
	{
		accept(first, into);
	}
	Ok(())
}

/// `"image.exe","1234","Console","1","12,345 K"`: the image name, unless it runs in the
/// non-interactive services session. The session name is localized; its number is not.
#[cfg(test)]
fn interactive_image(line: &str) -> Option<&str> {
	let mut fields = line.strip_prefix('"')?.split("\",\"");
	let name = fields.next()?;
	let session = fields.nth(2)?;
	(session.trim() != "0").then_some(name)
}

#[cfg(target_os = "linux")]
mod native {
	use super::{MAX_PROCESSES, accept, accept_cmdline};
	use std::fs;

	/// `/proc/<pid>/exe` is the real image; `cmdline`'s first word covers interpreted
	/// launches (and Wine/Proton, where the Windows executable only appears there).
	pub fn running() -> std::io::Result<Vec<String>> {
		let mut paths = Vec::new();
		for entry in fs::read_dir("/proc")? {
			if paths.len() >= MAX_PROCESSES {
				break;
			}
			let Ok(entry) = entry else { continue };
			let name = entry.file_name();
			let Some(name) = name.to_str() else { continue };
			if name.parse::<u32>().is_err() {
				continue;
			}
			let directory = entry.path();
			if let Ok(target) = fs::read_link(directory.join("exe"))
				&& let Some(target) = target.to_str()
			{
				accept(target, &mut paths);
			}
			// Bounded read: a command line may be megabytes, but only argv[0] is used.
			if let Ok(cmdline) = fs::File::open(directory.join("cmdline")) {
				let _ = accept_cmdline(cmdline, &mut paths);
			}
		}
		Ok(paths)
	}
}

#[cfg(target_os = "macos")]
mod native {
	use super::{MAX_PROCESSES, accept};
	use std::process::Command;

	/// `ps` reports the executable path of every process this user may see, without
	/// arguments and without the private-API entitlements a direct sysctl walk needs.
	pub fn running() -> std::io::Result<Vec<String>> {
		let output = Command::new("/bin/ps").args(["-Axo", "comm="]).output()?;
		if !output.status.success() {
			return Err(std::io::Error::other("process list is unavailable"));
		}
		let mut paths = Vec::new();
		for line in String::from_utf8_lossy(&output.stdout).lines() {
			if paths.len() >= MAX_PROCESSES {
				break;
			}
			accept(line, &mut paths);
		}
		Ok(paths)
	}
}

#[cfg(target_os = "windows")]
mod native {
	use super::{MAX_PROCESSES, accept};
	use windows::Win32::System::RemoteDesktop::{
		WTS_PROCESS_INFOW, WTSEnumerateProcessesW, WTSFreeMemory,
	};

	/// The session table names every image without opening any process (elevated games
	/// included), in microseconds; `tasklist`, which this replaces, cost a quarter second of
	/// CPU a scan. Session 0 holds only services, never a game the user is playing; Intel's
	/// `LMS.exe` service there otherwise matches "Last Man Standing".
	pub fn running() -> std::io::Result<Vec<String>> {
		let mut table: *mut WTS_PROCESS_INFOW = std::ptr::null_mut();
		let mut count = 0u32;
		// SAFETY: Windows allocates the table and owns it until WTSFreeMemory below; it holds
		// `count` entries, each name a NUL-terminated string inside that allocation.
		#[allow(unsafe_code)]
		unsafe {
			WTSEnumerateProcessesW(None, 0, 1, &mut table, &mut count)
				.map_err(std::io::Error::other)?;
			let mut paths = Vec::new();
			if !table.is_null() {
				for entry in std::slice::from_raw_parts(table, count as usize) {
					if paths.len() >= MAX_PROCESSES {
						break;
					}
					if entry.SessionId != 0
						&& !entry.pProcessName.is_null()
						&& let Ok(name) = entry.pProcessName.to_string()
					{
						accept(&name, &mut paths);
					}
				}
				WTSFreeMemory(table.cast());
			}
			Ok(paths)
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[cfg(target_os = "windows")]
	#[test]
	fn this_test_finds_itself_running() {
		let me = std::env::current_exe().unwrap();
		let me = me.file_name().unwrap().to_string_lossy().to_lowercase();
		let running = running().unwrap();
		assert!(running.len() > 10, "{running:?}");
		assert!(
			running.iter().any(|name| name.to_lowercase() == me),
			"{me} not in {running:?}"
		);
		// Services in session 0 are left out.
		assert!(
			!running
				.iter()
				.any(|name| name.eq_ignore_ascii_case("smss.exe"))
		);
	}

	#[test]
	fn windows_services_session_is_ignored() {
		assert_eq!(
			interactive_image(r#""LMS.exe","4321","Services","0","8,120 K""#),
			None
		);
		assert_eq!(
			interactive_image(r#""lms.exe","1234","Console","1","12,345 K""#),
			Some("lms.exe")
		);
		assert_eq!(interactive_image("INFO: No tasks are running"), None);
		assert_eq!(interactive_image(r#""short","1""#), None);
	}

	#[test]
	fn cmdline_reads_are_bounded_and_only_accept_complete_first_paths() {
		let mut command = b"/usr/bin/game\0".to_vec();
		command.extend(vec![b'x'; 1024 * 1024]);
		let mut reader = std::io::Cursor::new(command);
		let mut paths = Vec::new();
		accept_cmdline(&mut reader, &mut paths).unwrap();
		assert_eq!(reader.position(), (MAX_PATH + 1) as u64);
		assert_eq!(paths, ["/usr/bin/game"]);

		let exact = vec![b'x'; MAX_PATH];
		accept_cmdline(exact.as_slice(), &mut paths).unwrap();
		let mut terminated = exact.clone();
		terminated.push(0);
		accept_cmdline(terminated.as_slice(), &mut paths).unwrap();
		assert_eq!(paths.len(), 3);
		assert_eq!(paths[1].len(), MAX_PATH);
		assert_eq!(paths[1], paths[2]);

		let overlong = vec![b'x'; MAX_PATH + 1];
		for invalid in [overlong.as_slice(), b"\xff\0", b"\0", b""] {
			accept_cmdline(invalid, &mut paths).unwrap();
		}
		assert_eq!(paths.len(), 3);

		{
			let mut paths = Vec::new();
			accept("", &mut paths);
			accept("  ", &mut paths);
			accept("/usr/bin/game\u{7}", &mut paths);
			accept(&"x".repeat(MAX_PATH + 1), &mut paths);
			assert!(paths.is_empty());
			accept("  /usr/bin/game  ", &mut paths);
			assert_eq!(paths, ["/usr/bin/game"]);
			let mut full = vec![String::new(); MAX_PROCESSES];
			accept("/usr/bin/game", &mut full);
			assert_eq!(full.len(), MAX_PROCESSES);
		}
	}
}
