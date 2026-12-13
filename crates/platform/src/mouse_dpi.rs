//! How many counts per inch this PC's mouse sends. Windows does not know, so this asks the mouse:
//! Logitech's answer over HID++ 2.0, with features 0x2201 and 0x2202 as Solaar and libratbag
//! document them (unofficial). Only questions are sent; nothing on the mouse changes.

/// Asks the connected mice, for up to about two seconds. `None` where none answers.
#[cfg(not(target_os = "windows"))]
pub fn read() -> Option<u16> {
	None
}

#[cfg(target_os = "windows")]
pub use windows_hid::read;

/// The answer to a HID++ 2.0 question: its parameters, or `None` for anything else, which other
/// programs' questions and the mouse's own news are.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn answer<'a>(report: &'a [u8], question: &[u8]) -> Option<&'a [u8]> {
	// Report, device, feature and function with the number this program signs with.
	(report.len() == 20 && report[..4] == question[..4]).then(|| &report[4..])
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod windows_hid {
	use std::ffi::c_void;
	use std::time::{Duration, Instant};
	use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE};
	use windows::Win32::Storage::FileSystem::{
		CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
		ReadFile, WriteFile,
	};
	use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResultEx, OVERLAPPED};
	use windows::Win32::UI::Input::{
		GetRawInputDeviceInfoW, GetRawInputDeviceList, RAWINPUTDEVICELIST, RID_DEVICE_INFO,
		RIDI_DEVICEINFO, RIDI_DEVICENAME, RIM_TYPEHID,
	};
	use windows::core::PCWSTR;

	const LOGITECH: u32 = 0x046D;
	/// The long HID++ report and its length, on receivers and cables, and over Bluetooth.
	const LONG: u8 = 0x11;
	const PAGES: [(u16, u16); 2] = [(0xFF00, 0x0002), (0xFF43, 0x0202)];
	/// Marks this program's questions; the answers carry it back.
	const SIGNATURE: u8 = 0x0B;
	const WAIT: Duration = Duration::from_millis(250);
	const DEADLINE: Duration = Duration::from_secs(2);

	/// An open HID collection; reads and writes give up after [`WAIT`].
	struct Device(HANDLE);

	impl Drop for Device {
		fn drop(&mut self) {
			// SAFETY: the handle came from CreateFileW and is closed once.
			let _ = unsafe { CloseHandle(self.0) };
		}
	}

	impl Device {
		fn open(path: &[u16]) -> Option<Self> {
			// SAFETY: `path` ends in a zero, as Windows wrote it.
			unsafe {
				CreateFileW(
					PCWSTR(path.as_ptr()),
					GENERIC_READ.0 | GENERIC_WRITE.0,
					FILE_SHARE_READ | FILE_SHARE_WRITE,
					None,
					OPEN_EXISTING,
					FILE_FLAG_OVERLAPPED,
					None,
				)
			}
			.ok()
			.map(Self)
		}

		/// Waits for the transfer started with `overlapped`, or takes it back.
		fn finish(&self, overlapped: &OVERLAPPED, wait: Duration) -> Option<usize> {
			let mut moved = 0;
			// SAFETY: `overlapped` is the one the transfer was started with; when the wait runs
			// out the transfer is cancelled and waited for, so nothing writes after this.
			unsafe {
				let wait = wait.as_millis() as u32;
				if GetOverlappedResultEx(self.0, overlapped, &mut moved, wait, false).is_ok() {
					return Some(moved as usize);
				}
				let _ = CancelIoEx(self.0, Some(overlapped));
				let _ = GetOverlappedResultEx(self.0, overlapped, &mut moved, u32::MAX, false);
			}
			None
		}

		/// Asks `function` of `feature` on the receiver's device `index`.
		fn ask(&self, index: u8, feature: u8, function: u8, given: &[u8]) -> Option<[u8; 16]> {
			let mut question = [0; 20];
			question[..4].copy_from_slice(&[LONG, index, feature, function << 4 | SIGNATURE]);
			question[4..4 + given.len()].copy_from_slice(given);
			let overlapped = OVERLAPPED::default();
			// SAFETY: the buffer and `overlapped` outlive the transfer: `finish` waits for it.
			let _ = unsafe {
				WriteFile(
					self.0,
					Some(&question),
					None,
					Some((&raw const overlapped).cast_mut()),
				)
			};
			self.finish(&overlapped, WAIT)?;
			let until = Instant::now() + WAIT;
			loop {
				let left = until.checked_duration_since(Instant::now())?;
				let mut report = [0; 64];
				let overlapped = OVERLAPPED::default();
				// SAFETY: as above.
				let _ = unsafe {
					ReadFile(
						self.0,
						Some(&mut report),
						None,
						Some((&raw const overlapped).cast_mut()),
					)
				};
				let length = self.finish(&overlapped, left)?;
				if let Some(answer) = super::answer(&report[..length], &question) {
					return answer.try_into().ok();
				}
			}
		}

		fn dpi(&self, index: u8) -> Option<u16> {
			// Newer mice keep it under the second feature, with another function to read it.
			[(0x2201_u16, 2), (0x2202, 5)]
				.into_iter()
				.find_map(|(feature, function)| {
					let at = self.ask(index, 0, 0, &feature.to_be_bytes())?[0];
					let answer = (at != 0).then(|| self.ask(index, at, function, &[0]))??;
					Some(u16::from_be_bytes([answer[1], answer[2]]))
				})
				.filter(|dpi| (50..=32_000).contains(dpi))
		}
	}

	/// The paths of the collections that speak HID++ on Logitech's devices.
	fn paths() -> Vec<Vec<u16>> {
		let size = size_of::<RAWINPUTDEVICELIST>() as u32;
		let mut count = 0;
		// SAFETY: the first call only counts; the second writes at most `count` entries.
		let mut devices = unsafe {
			GetRawInputDeviceList(None, &mut count, size);
			vec![RAWINPUTDEVICELIST::default(); count as usize]
		};
		// SAFETY: as above.
		let found = unsafe { GetRawInputDeviceList(Some(devices.as_mut_ptr()), &mut count, size) };
		devices.truncate(if found == u32::MAX { 0 } else { found as usize });
		let mut paths = Vec::new();
		for device in devices.iter().filter(|device| device.dwType == RIM_TYPEHID) {
			let mut info = RID_DEVICE_INFO {
				cbSize: size_of::<RID_DEVICE_INFO>() as u32,
				..Default::default()
			};
			let mut length = info.cbSize;
			// SAFETY: `info` is of the size given; for this device type Windows fills `hid`.
			let hid = unsafe {
				let into = Some((&raw mut info).cast::<c_void>());
				if GetRawInputDeviceInfoW(Some(device.hDevice), RIDI_DEVICEINFO, into, &mut length)
					== u32::MAX
				{
					continue;
				}
				info.Anonymous.hid
			};
			if hid.dwVendorId != LOGITECH || !PAGES.contains(&(hid.usUsagePage, hid.usUsage)) {
				continue;
			}
			let mut path = vec![0_u16; 512];
			let mut length = path.len() as u32;
			// SAFETY: writes at most `length` characters, the zero at the end included.
			let written = unsafe {
				let into = Some(path.as_mut_ptr().cast::<c_void>());
				GetRawInputDeviceInfoW(Some(device.hDevice), RIDI_DEVICENAME, into, &mut length)
			};
			if written != u32::MAX && path.last() == Some(&0) {
				paths.push(path);
			}
		}
		paths
	}

	pub fn read() -> Option<u16> {
		let until = Instant::now() + DEADLINE;
		paths().iter().find_map(|path| {
			let device = Device::open(path)?;
			// Behind a receiver the mouse is one of the first devices; on a cable it is 0xFF.
			[0x01, 0xFF, 0x02, 0x03]
				.into_iter()
				.take_while(|_| Instant::now() < until)
				.find_map(|index| device.dpi(index))
		})
	}
}

#[cfg(test)]
mod tests {
	#[test]
	fn only_answers_to_the_own_question_count() {
		let mut question = [0; 20];
		question[..4].copy_from_slice(&[0x11, 1, 7, 0x2B]);
		let mut report = question;
		report[5..7].copy_from_slice(&1600_u16.to_be_bytes());
		assert_eq!(super::answer(&report, &question).unwrap()[1..3], [6, 64]);
		// The same question from another program, an error, and something short.
		report[3] = 0x21;
		assert!(super::answer(&report, &question).is_none());
		report[2] = 0xFF;
		assert!(super::answer(&report, &question).is_none());
		assert!(super::answer(&question[..7], &question).is_none());
	}

	#[cfg(target_os = "windows")]
	#[test]
	#[ignore = "asks the mouse connected to this PC"]
	fn the_mouse_on_this_pc_says_its_dpi() {
		let started = std::time::Instant::now();
		let dpi = super::read();
		println!("{dpi:?} after {:?}", started.elapsed());
		assert!(dpi.is_some());
	}
}
