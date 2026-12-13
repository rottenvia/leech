//! How many counts per inch this PC's mouse sends. Windows does not know, so this asks the mouse
//! itself, in its maker's own language. Makers do not publish these: they come from open-source
//! projects that read the same mice (named at each one). Only questions are sent, nothing on the
//! mouse changes, and an answer that does not check out counts as none.
#![cfg_attr(not(target_os = "windows"), allow(dead_code))]
use std::time::Duration;

/// A mouse's vendor and product number.
pub type MouseId = (u16, u16);

/// What [`read`] found out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reading {
	/// The mouse that moved last where that is known, otherwise the one that answered.
	pub mouse: Option<MouseId>,
	/// Its DPI, if it says.
	pub dpi: Option<u16>,
}

/// Asks the mouse in use, for up to about two seconds.
#[cfg(not(target_os = "windows"))]
pub fn read() -> Reading {
	Reading::default()
}

#[cfg(target_os = "windows")]
pub use windows_hid::read;

/// The DPI mice are sold with; anything else is a misread answer.
const RANGE: std::ops::RangeInclusive<u32> = 50..=60_000;

/// One of the collections Windows splits a device into. Lengths are in bytes and count the
/// report's number.
#[derive(Clone, Copy, Debug, Default)]
struct Kind {
	id: MouseId,
	page: u16,
	usage: u16,
	input: u16,
	output: u16,
	feature: u16,
}

/// A way to ask a mouse. Reports start with their number, 0 where the mouse has only one, and
/// are filled up with zeros.
trait Link {
	/// Sends a feature report.
	fn set(&self, report: &[u8]) -> bool;
	/// Reads the feature report `number`.
	fn get(&self, number: u8) -> Option<Vec<u8>>;
	/// Writes `question` and waits for the report that `fits`; others are the mouse's own news
	/// or answers to other programs.
	fn ask(&self, question: &[u8], fits: &dyn Fn(&[u8]) -> bool) -> Option<Vec<u8>>;
}

type Way = fn(&dyn Link, MouseId) -> Option<u32>;

/// How to ask a device with this collection, if its language is known. Never a device that is
/// not known to understand the question.
fn way(kind: &Kind) -> Option<Way> {
	let vendor_page = kind.page >= 0xFF00;
	match kind.id {
		(0x046D, _) if matches!((kind.page, kind.usage), (0xFF00, 2) | (0xFF43, 0x0202)) => {
			Some(logitech)
		}
		(0x1532, _) if kind.feature == 91 => Some(razer),
		(0x3554 | 0x3710 | 0x373B, _) | (0x25A7, 0xFA7B | 0xFA7C)
			if vendor_page && kind.input >= 17 && kind.output >= 17 =>
		{
			Some(compx)
		}
		(0x3710, _) if kind.feature == 65 => Some(pulsar),
		(0x258A, 0x0027 | 0x0029 | 0x0033 | 0x0036 | 0x0051 | 0x1007) | (0x3794, 0xA000)
			if vendor_page && kind.feature == 520 =>
		{
			Some(sinowealth)
		}
		(0x0B05, _) if vendor_page && kind.input == 65 && kind.output == 65 => Some(asus),
		(0x3367, _) if vendor_page && kind.feature >= 1041 => Some(endgame),
		_ => None,
	}
}

fn little(bytes: &[u8], at: usize) -> Option<u32> {
	Some(u32::from(u16::from_le_bytes([
		*bytes.get(at)?,
		*bytes.get(at + 1)?,
	])))
}

fn big(bytes: &[u8], at: usize) -> Option<u32> {
	Some(u32::from(u16::from_be_bytes([
		*bytes.get(at)?,
		*bytes.get(at + 1)?,
	])))
}

fn sum(bytes: &[u8]) -> u8 {
	bytes.iter().fold(0, |sum, byte| sum.wrapping_add(*byte))
}

fn pause(millis: u64) {
	std::thread::sleep(Duration::from_millis(millis));
}

/// Logitech: HID++ 2.0, features 0x2201 and 0x2202, as Solaar and libratbag document them.
fn logitech(link: &dyn Link, _: MouseId) -> Option<u32> {
	/// Marks this program's questions; the answers carry it back.
	const SIGNATURE: u8 = 0x0B;
	let ask = |device: u8, feature: u8, function: u8, given: &[u8]| {
		let mut question = [0; 20];
		question[..4].copy_from_slice(&[0x11, device, feature, function << 4 | SIGNATURE]);
		question[4..4 + given.len()].copy_from_slice(given);
		let answer = link.ask(&question, &|report| {
			report.len() == 20
				&& (report[..4] == question[..4]
					// "No such device" and the like: do not wait for more.
					|| report[..5] == [0x11, device, 0xFF, feature, question[3]])
		})?;
		(answer[2] == feature).then(|| answer[4..].to_vec())
	};
	// Behind a receiver the mouse is one of the first devices; on a cable it is 0xFF.
	[0x01, 0xFF, 0x02, 0x03].into_iter().find_map(|device| {
		// Newer mice keep it under the second feature, with another function to read it.
		[(0x2201_u16, 2), (0x2202, 5)]
			.into_iter()
			.find_map(|(feature, function)| {
				let at = ask(device, 0, 0, &feature.to_be_bytes())?[0];
				let answer = (at != 0).then(|| ask(device, at, function, &[0]))??;
				big(&answer, 1).filter(|dpi| RANGE.contains(dpi))
			})
	})
}

/// Razer: the 90-byte report of openrazer, class 0x04, question 0x85, for the DPI in use now.
fn razer(link: &dyn Link, _: MouseId) -> Option<u32> {
	let check = |report: &[u8]| report[3..89].iter().fold(0, |sum, byte| sum ^ byte);
	// Which number a model answers to depends on its age.
	[0x1F, 0x3F, 0xFF].into_iter().find_map(|number| {
		let mut question = [0_u8; 91];
		question[2] = number;
		question[6..9].copy_from_slice(&[7, 0x04, 0x85]);
		question[89] = check(&question);
		// Wireless ones take longer. The mouse keeps one answer, which another program's
		// question may have replaced: only this one's counts.
		[5, 15, 30, 60, 120]
			.into_iter()
			.take_while({
				let mut sent = false;
				move |_| std::mem::replace(&mut sent, true) || link.set(&question)
			})
			.find_map(|wait| {
				pause(wait);
				let answer = link.get(0).filter(|answer| answer.len() >= 91)?;
				let own = answer[1] == 2
					&& answer[7..9] == question[7..9]
					&& answer[89] == check(&answer);
				own.then(|| big(&answer, 10))?
			})
			.filter(|dpi| RANGE.contains(dpi))
	})
}

/// The 17-byte reports of Compx and Nordic mice, sold by Pulsar, VXE, ATK, Lamzu and others, as
/// pulsar-mouse-linux, libatk and lamzu-cfg read them. Other commands in this language reset or
/// erase the mouse: none but these two may ever be sent.
fn compx(link: &dyn Link, (vendor, _): MouseId) -> Option<u32> {
	const READ: u8 = 0x08;
	const WHO: u8 = 0x01;
	let ask = |command: u8, at: u16, length: u8, given: &[u8]| {
		let [high, low] = at.to_be_bytes();
		let mut question = [0; 17];
		question[..6].copy_from_slice(&[0x08, command, 0, high, low, length]);
		question[6..6 + given.len()].copy_from_slice(given);
		question[16] = 0x55_u8.wrapping_sub(sum(&question));
		link.ask(&question, &|report| {
			report.len() >= 17 && report[..6] == question[..6] && sum(&report[..17]) == 0x55
		})
	};
	// How finely the sensor counts. Only Pulsar's newer mice differ, by model.
	let step = if vendor == 0x3710 {
		let who = ask(WHO, 0, 8, &[0x11, 0x22, 0x33, 0x44])?;
		match (who[10], who[11]) {
			(0x57, 68 | 69 | 91..=94 | 99 | 100) => 50,
			// These keep their steps elsewhere.
			(0x57, 101 | 107 | 108 | 110..=115 | 120..) => return None,
			(0x57, _) => 10,
			_ => return None,
		}
	} else {
		50
	};
	// Each setting is followed by what makes it 0x55: how many steps there are, and the one in use.
	let head = ask(READ, 0, 6, &[])?;
	let (steps, now) = (head[8], head[10]);
	if sum(&head[8..10]) != 0x55 || sum(&head[10..12]) != 0x55 || steps > 8 || now >= steps {
		return None;
	}
	let set = ask(READ, 0x0C + 4 * u16::from(now), 4, &[])?;
	// The highest settings are stored in a way that differs between sensors (bits 0, 1, 4, 5).
	if sum(&set[6..10]) != 0x55 || set[8] & 0x33 != 0 {
		return None;
	}
	Some((u32::from(set[6]) + 256 * u32::from(set[8] >> 2 & 3) + 1) * step)
}

/// Pulsar's other mice: one question for the DPI in use now, as pulsar-mouse-linux and
/// PulsarBattery ask it.
fn pulsar(link: &dyn Link, _: MouseId) -> Option<u32> {
	let mut question = [0_u8; 65];
	question[2..5].copy_from_slice(&[0x05, 0x82, 0x05]);
	let total: u16 = question.iter().map(|byte| u16::from(*byte)).sum();
	question[63..].copy_from_slice(&total.to_le_bytes());
	link.set(&question).then_some(())?;
	(0..6).find_map(|_| {
		pause(50);
		let answer = link.get(0).filter(|answer| answer.len() >= 65)?;
		(answer[1] == 1 && answer[2..5] == question[2..5]).then(|| little(&answer, 8))?
	})
}

/// Glorious and other mice with a SinoWealth chip, as libratbag reads them. Its other commands
/// include the one that erases the firmware: none but these two may ever be sent.
fn sinowealth(link: &dyn Link, _: MouseId) -> Option<u32> {
	const PROFILE: u8 = 0x02;
	const SETTINGS: u8 = 0x11;
	link.set(&[5, PROFILE, 0, 0, 0, 0]).then_some(())?;
	let answer = link.get(5)?;
	let profile = *answer.get(2).filter(|_| answer[1] == PROFILE)?;
	let settings = SETTINGS + 0x10 * profile.checked_sub(1).filter(|index| *index < 3)?;
	link.set(&[5, settings, 0, 0, 0, 0]).then_some(())?;
	let answer = link.get(4).filter(|answer| answer.len() >= 29)?;
	// The sensor says what its numbers start at.
	let first = match answer[9] {
		0x06 | 0x0B | 0x0E => 1,
		0x08 | 0x0F => 0,
		_ => return None,
	};
	let apart = answer[10] & 0x80 != 0;
	let now = usize::from(answer[11] >> 4).checked_sub(1)?;
	let slot = (0..8).filter(|slot| answer[12] >> slot & 1 == 0).nth(now)?;
	let raw = answer[13 + if apart { 2 * slot } else { slot }];
	Some((u32::from(raw) + first) * 100)
}

/// ASUS ROG and TUF, as libratbag reads them, for the models whose layout it knows.
fn asus(link: &dyn Link, (_, product): MouseId) -> Option<u32> {
	let (steps, unit) = match product {
		0x1816 | 0x1845 | 0x1846 | 0x1847 | 0x18B4 => (2, 50),
		0x1877 | 0x18CD => (2, 100),
		0x18E1 | 0x1947 | 0x1949 | 0x1977 | 0x1979 | 0x1A03 | 0x1A66 | 0x1A68 | 0x1A88 | 0x1A92
		| 0x1A9B => (4, 50),
		0x18E3 | 0x18E5 | 0x1958 | 0x195C | 0x195E | 0x1960 => (4, 100),
		_ => return None,
	};
	let ask = |what: u8| {
		let mut question = [0; 65];
		question[1..3].copy_from_slice(&[0x12, what]);
		link.ask(&question, &|report| {
			report.len() >= 64 && report[..3] == question[..3]
		})
	};
	let now = usize::from(ask(0x00)?[12])
		.checked_sub(1)
		.filter(|now| *now < steps)?;
	Some((little(&ask(0x04)?, 5 + 2 * now)? + 1) * unit)
}

/// Endgame Gear, as egg-mouse-battery-indicator reads its settings.
fn endgame(link: &dyn Link, _: MouseId) -> Option<u32> {
	let mut question = [0; 64];
	question[..2].copy_from_slice(&[0xA1, 0x12]);
	link.set(&question).then_some(())?;
	pause(220);
	let answer = link
		.get(0xA0)
		.filter(|answer| answer.len() >= 1040 && answer[1] == 1)?;
	let settings = &answer[16..];
	let now = usize::from(settings[0x0D] & 3);
	let steps = usize::from(settings[0x0E]);
	((1..=4).contains(&steps) && now < steps).then(|| little(settings, 0x24 + 5 * now))?
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod windows_hid {
	use super::{Kind, Link, MouseId, RANGE, Reading, way};
	use std::ffi::c_void;
	use std::time::{Duration, Instant};
	use windows::Win32::Devices::HumanInterfaceDevice::{
		HIDD_ATTRIBUTES, HIDP_CAPS, HIDP_STATUS_SUCCESS, HidD_FreePreparsedData,
		HidD_GetAttributes, HidD_GetFeature, HidD_GetPreparsedData, HidD_SetFeature, HidP_GetCaps,
		PHIDP_PREPARSED_DATA,
	};
	use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE};
	use windows::Win32::Storage::FileSystem::{
		CreateFileW, FILE_FLAG_OVERLAPPED, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ,
		FILE_SHARE_WRITE, OPEN_EXISTING, ReadFile, WriteFile,
	};
	use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResultEx, OVERLAPPED};
	use windows::Win32::UI::Input::{
		GetRawInputDeviceInfoW, GetRawInputDeviceList, RAWINPUTDEVICELIST, RIDI_DEVICENAME,
	};
	use windows::core::PCWSTR;

	/// How long a mouse may take over one answer.
	const WAIT: Duration = Duration::from_millis(250);

	struct Handle(HANDLE);

	impl Drop for Handle {
		fn drop(&mut self) {
			// SAFETY: the handle came from CreateFileW and is closed once.
			let _ = unsafe { CloseHandle(self.0) };
		}
	}

	impl Handle {
		/// Opens a device without stopping anyone else from using it. Asking for no access at
		/// all is enough for feature reports, and works on mice, which Windows keeps to itself.
		fn open(path: &[u16], access: u32, flags: FILE_FLAGS_AND_ATTRIBUTES) -> Option<Self> {
			// SAFETY: `path` ends in a zero, as Windows wrote it.
			unsafe {
				CreateFileW(
					PCWSTR(path.as_ptr()),
					access,
					FILE_SHARE_READ | FILE_SHARE_WRITE,
					None,
					OPEN_EXISTING,
					flags,
					None,
				)
			}
			.ok()
			.map(Self)
		}

		fn kind(&self) -> Option<Kind> {
			let mut about = HIDD_ATTRIBUTES {
				Size: size_of::<HIDD_ATTRIBUTES>() as u32,
				..Default::default()
			};
			let mut caps = HIDP_CAPS::default();
			let mut data = PHIDP_PREPARSED_DATA::default();
			// SAFETY: each call fills the structure it is given; the data is given back.
			let known = unsafe {
				if !HidD_GetAttributes(self.0, &mut about) {
					return None;
				}
				if !HidD_GetPreparsedData(self.0, &mut data) {
					return None;
				}
				let known = HidP_GetCaps(data, &mut caps) == HIDP_STATUS_SUCCESS;
				let _ = HidD_FreePreparsedData(data);
				known
			};
			known.then_some(Kind {
				id: (about.VendorID, about.ProductID),
				page: caps.UsagePage,
				usage: caps.Usage,
				input: caps.InputReportByteLength,
				output: caps.OutputReportByteLength,
				feature: caps.FeatureReportByteLength,
			})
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
	}

	/// A collection of a connected device.
	struct Collection {
		path: Vec<u16>,
		handle: Handle,
		kind: Kind,
	}

	/// A mouse to ask: `main` for reports, and all its collections for feature reports, which
	/// some keep apart.
	struct Asked<'a> {
		main: &'a Collection,
		all: Vec<&'a Collection>,
		talk: Option<Handle>,
	}

	impl Link for Asked<'_> {
		fn set(&self, report: &[u8]) -> bool {
			self.all.iter().any(|collection| {
				let mut report = report.to_vec();
				report.resize(report.len().max(collection.kind.feature.into()), 0);
				// SAFETY: the buffer is as long as said; a device without this report refuses.
				unsafe {
					HidD_SetFeature(
						collection.handle.0,
						report.as_ptr().cast(),
						report.len() as u32,
					)
				}
			})
		}

		fn get(&self, number: u8) -> Option<Vec<u8>> {
			self.all.iter().find_map(|collection| {
				let mut report = vec![0_u8; collection.kind.feature.into()];
				*report.first_mut()? = number;
				// SAFETY: writes at most the length said.
				unsafe {
					HidD_GetFeature(
						collection.handle.0,
						report.as_mut_ptr().cast(),
						report.len() as u32,
					)
				}
				.then_some(report)
			})
		}

		fn ask(&self, question: &[u8], fits: &dyn Fn(&[u8]) -> bool) -> Option<Vec<u8>> {
			let talk = self.talk.as_ref()?;
			let mut question = question.to_vec();
			question.resize(question.len().max(self.main.kind.output.into()), 0);
			let overlapped = OVERLAPPED::default();
			// SAFETY: the buffer and `overlapped` outlive the transfer: `finish` waits for it.
			let _ = unsafe {
				WriteFile(
					talk.0,
					Some(&question),
					None,
					Some((&raw const overlapped).cast_mut()),
				)
			};
			talk.finish(&overlapped, WAIT)?;
			let until = Instant::now() + WAIT;
			loop {
				let left = until.checked_duration_since(Instant::now())?;
				let mut report = vec![0; self.main.kind.input.into()];
				let overlapped = OVERLAPPED::default();
				// SAFETY: as above.
				let _ = unsafe {
					ReadFile(
						talk.0,
						Some(&mut report),
						None,
						Some((&raw const overlapped).cast_mut()),
					)
				};
				report.truncate(talk.finish(&overlapped, left)?);
				if fits(&report) {
					return Some(report);
				}
			}
		}
	}

	/// The path of a device Windows takes input from.
	fn path(device: HANDLE) -> Option<Vec<u16>> {
		let mut path = vec![0_u16; 512];
		let mut length = path.len() as u32;
		// SAFETY: writes at most `length` characters, the zero at the end included.
		let written = unsafe {
			let into = Some(path.as_mut_ptr().cast::<c_void>());
			GetRawInputDeviceInfoW(Some(device), RIDI_DEVICENAME, into, &mut length)
		};
		(written != u32::MAX && path.last() == Some(&0)).then_some(path)
	}

	fn collection(device: HANDLE) -> Option<Collection> {
		let path = path(device)?;
		let handle = Handle::open(&path, 0, FILE_FLAGS_AND_ATTRIBUTES(0))?;
		let kind = handle.kind()?;
		Some(Collection { path, handle, kind })
	}

	/// The devices Windows takes input from.
	fn devices() -> Vec<HANDLE> {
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
		devices.iter().map(|device| device.hDevice).collect()
	}

	pub fn read() -> Reading {
		let collections = devices()
			.into_iter()
			.filter_map(collection)
			.collect::<Vec<_>>();
		// With several mice, the one in the hand counts, and no other one's answer.
		let moved = crate::raw_mouse::moved()
			.and_then(collection)
			.map(|collection| collection.kind.id);
		let mut asked: Vec<(MouseId, usize)> = Vec::new();
		for main in &collections {
			let id = main.kind.id;
			let Some(way) = way(&main.kind).filter(|_| moved.is_none_or(|moved| moved == id))
			else {
				continue;
			};
			// One that does not answer in one place will not in ten.
			match asked.iter_mut().find(|(asked, _)| *asked == id) {
				Some((_, 3..)) => continue,
				Some((_, times)) => *times += 1,
				None => asked.push((id, 1)),
			}
			let mut all = vec![main];
			all.extend(
				collections
					.iter()
					.filter(|other| other.kind.id == id && !std::ptr::eq(*other, main)),
			);
			let mouse = Asked {
				main,
				all,
				talk: (main.kind.output > 0)
					.then(|| {
						let access = GENERIC_READ.0 | GENERIC_WRITE.0;
						Handle::open(&main.path, access, FILE_FLAG_OVERLAPPED)
					})
					.flatten(),
			};
			if let Some(dpi) = way(&mouse, id).filter(|dpi| RANGE.contains(dpi)) {
				return Reading {
					mouse: Some(id),
					dpi: Some(dpi as u16),
				};
			}
		}
		Reading {
			mouse: moved,
			dpi: None,
		}
	}

	/// What is connected, for the test run by hand.
	#[cfg(test)]
	pub(super) fn connected() -> Vec<Kind> {
		let found = devices().into_iter().filter_map(collection);
		found.map(|collection| collection.kind).collect()
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::cell::RefCell;

	/// A mouse that answers from a list, and keeps what it was sent.
	#[derive(Default)]
	struct Fake {
		answers: RefCell<Vec<Vec<u8>>>,
		sent: RefCell<Vec<Vec<u8>>>,
	}

	impl Fake {
		fn new(answers: &[&[u8]]) -> Self {
			Self {
				answers: RefCell::new(answers.iter().rev().map(|answer| answer.to_vec()).collect()),
				..Self::default()
			}
		}
	}

	impl Link for Fake {
		fn set(&self, report: &[u8]) -> bool {
			self.sent.borrow_mut().push(report.to_vec());
			true
		}
		fn get(&self, number: u8) -> Option<Vec<u8>> {
			let answer = self.answers.borrow_mut().pop()?;
			assert_eq!(answer[0], number);
			Some(answer)
		}
		fn ask(&self, question: &[u8], fits: &dyn Fn(&[u8]) -> bool) -> Option<Vec<u8>> {
			self.sent.borrow_mut().push(question.to_vec());
			let mut answers = self.answers.borrow_mut();
			std::iter::from_fn(|| answers.pop()).find(|answer| fits(answer))
		}
	}

	/// `parts` written into `length` zeros.
	fn report(length: usize, parts: &[(usize, &[u8])]) -> Vec<u8> {
		let mut report = vec![0; length];
		for (at, part) in parts {
			report[*at..at + part.len()].copy_from_slice(part);
		}
		report
	}

	#[test]
	fn a_logitech_mouse_says_any_dpi() {
		let [high, low] = 1238_u16.to_be_bytes();
		// Another program's answer first, then no such device behind the receiver.
		let other = report(20, &[(0, &[0x11, 1, 0, 0x01, 9])]);
		let gone = report(20, &[(0, &[0x11, 1, 0xFF, 0, 0x0B, 8])]);
		let at = report(20, &[(0, &[0x11, 0xFF, 0, 0x0B, 7])]);
		let dpi = report(20, &[(0, &[0x11, 0xFF, 7, 0x2B, 0, high, low])]);
		let mouse = Fake::new(&[&other, &gone, &gone, &at, &dpi]);
		assert_eq!(logitech(&mouse, (0x046D, 1)), Some(1238));
	}

	#[test]
	fn a_razer_mouse_is_believed_only_when_the_answer_is_its_own() {
		let answer = |status: u8, question: u8| {
			let mut answer = report(
				91,
				&[(
					1,
					&[
						status, 0x1F, 0, 0, 0, 7, 4, question, 0, 0x04, 0xD6, 4, 0xD6,
					],
				)],
			);
			answer[89] = answer[3..89].iter().fold(0, |sum, byte| sum ^ byte);
			answer
		};
		let mut broken = answer(2, 0x85);
		broken[11] ^= 1;
		// Busy, the answer to another program, a broken one, its own.
		let mouse = Fake::new(&[
			&answer(1, 0x85),
			&answer(2, 0x80),
			&broken,
			&answer(2, 0x85),
		]);
		assert_eq!(razer(&mouse, (0x1532, 0x84)), Some(1238));
		let sent = mouse.sent.borrow();
		assert_eq!(sent.len(), 1);
		assert_eq!(sent[0][..10], [0, 0, 0x1F, 0, 0, 0, 7, 4, 0x85, 0]);
		assert_eq!(sent[0][89], 0x86);
	}

	#[test]
	fn a_compx_mouse_gives_the_step_in_use_and_is_only_read() {
		let answer = |head: [u8; 6], values: &[u8]| {
			let mut answer = report(17, &[(0, &head), (6, values)]);
			answer[16] = 0x55_u8.wrapping_sub(sum(&answer));
			answer
		};
		// Four steps, the third in use: 1300, as Linux-ATK wrote it down.
		let head = answer([8, 8, 0, 0, 0, 6], &[1, 0x54, 4, 0x51, 2, 0x53]);
		let set = answer([8, 8, 0, 0, 0x14, 4], &[0x19, 0x19, 0, 0x23]);
		let mouse = Fake::new(&[&head, &set]);
		assert_eq!(compx(&mouse, (0x3554, 0xF58A)), Some(1300));
		assert!(mouse.sent.borrow().iter().all(|sent| sent[1] == 8));
		assert!(mouse.sent.borrow().iter().all(|sent| sum(sent) == 0x55));
		// A finer sensor, whose model says so: 3200 from pulsar-mouse-linux.
		let who = answer([8, 1, 0, 0, 0, 8], &[0, 0, 0, 0, 0x57, 1]);
		let set = answer([8, 8, 0, 0, 0x14, 4], &[0x3F, 0x3F, 0x44, 0x93]);
		let mouse = Fake::new(&[&who, &head, &set]);
		assert_eq!(compx(&mouse, (0x3710, 0x5406)), Some(3200));
		// The highest settings read differently from sensor to sensor: no guess.
		let set = answer([8, 8, 0, 0, 0x14, 4], &[0x37, 0x37, 0x22, 0xC5]);
		assert_eq!(compx(&Fake::new(&[&head, &set]), (0x3554, 0xF58A)), None);
	}

	#[test]
	fn the_other_mice_say_their_dpi() {
		let live = report(65, &[(1, &[1, 5, 0x82, 5]), (8, &1238_u16.to_le_bytes())]);
		let waiting = report(65, &[(1, &[5, 5, 0x82, 5])]);
		let mouse = Fake::new(&[&waiting, &live]);
		assert_eq!(pulsar(&mouse, (0x3710, 0x3406)), Some(1238));
		assert_eq!(mouse.sent.borrow()[0][63..], [0x8C, 0]);

		// The second of three steps, the first slot being switched off.
		let profile = report(6, &[(0, &[5, 2, 1])]);
		let settings = report(
			520,
			&[
				(0, &[4, 0x11]),
				(9, &[6, 4, 0x23, 1]),
				(13, &[1, 3, 15, 31]),
			],
		);
		let mouse = Fake::new(&[&profile, &settings]);
		assert_eq!(sinowealth(&mouse, (0x258A, 0x36)), Some(1600));
		assert!(
			mouse
				.sent
				.borrow()
				.iter()
				.all(|sent| [2, 0x11].contains(&sent[1]))
		);

		let now = report(65, &[(1, &[0x12, 0]), (12, &[2])]);
		let table = report(65, &[(1, &[0x12, 4]), (5, &[7, 0, 31, 0])]);
		let mouse = Fake::new(&[&now, &table]);
		assert_eq!(asus(&mouse, (0x0B05, 0x1A92)), Some(1600));
		assert_eq!(asus(&Fake::new(&[&now, &table]), (0x0B05, 0x1234)), None);

		let settings = report(
			1041,
			&[
				(0, &[0xA0, 1]),
				(16 + 0x0D, &[1, 4]),
				(16 + 0x29, &1238_u16.to_le_bytes()),
			],
		);
		assert_eq!(
			endgame(&Fake::new(&[&settings]), (0x3367, 0x1982)),
			Some(1238)
		);
	}

	#[test]
	fn only_devices_of_a_known_kind_are_asked() {
		let keyboard = Kind {
			id: (0x258A, 0x010C),
			page: 0xFF00,
			usage: 1,
			input: 8,
			output: 0,
			feature: 520,
		};
		assert!(way(&keyboard).is_none());
		assert!(
			way(&Kind {
				id: (0x258A, 0x0036),
				..keyboard
			})
			.is_some()
		);
		assert!(
			way(&Kind {
				id: (0x1532, 0x0084),
				feature: 91,
				..Kind::default()
			})
			.is_some()
		);
		assert!(way(&Kind::default()).is_none());
	}

	#[cfg(target_os = "windows")]
	#[test]
	#[ignore = "asks the mouse connected to this PC"]
	fn the_mouse_on_this_pc_says_its_dpi() {
		for kind in windows_hid::connected() {
			println!("{kind:04X?} {}", way(&kind).is_some());
		}
		let started = std::time::Instant::now();
		let reading = read();
		println!("{reading:?} after {:?}", started.elapsed());
		assert!(reading.dpi.is_some());
	}
}
