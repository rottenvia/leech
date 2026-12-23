//! This PC's mouse as it moves, on a thread of its own, for the remote-control viewer: raw
//! counts straight from Windows instead of with the next frame of the window.
#![allow(unsafe_code)]
use crate::remote_input::MouseButton;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseEvent {
	/// Raw counts, without Windows' pointer speed.
	Motion {
		dx: i32,
		dy: i32,
	},
	Button {
		button: MouseButton,
		down: bool,
	},
	/// 120 a notch, up and right positive.
	Wheel {
		dx: i32,
		dy: i32,
	},
}

/// Adds `event`, merging motion that follows motion.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn push(events: &mut Vec<MouseEvent>, event: MouseEvent) {
	if let MouseEvent::Motion { dx, dy } = event
		&& let Some(MouseEvent::Motion { dx: x, dy: y }) = events.last_mut()
	{
		*x = x.saturating_add(dx);
		*y = y.saturating_add(dy);
		return;
	}
	events.push(event);
}

#[cfg(target_os = "windows")]
pub(crate) use windows_mouse::moved;
#[cfg(target_os = "windows")]
pub use windows_mouse::{RawMouse, in_front, place, pointer};

#[cfg(target_os = "windows")]
mod windows_mouse {
	use super::{MouseButton, MouseEvent, push};
	use crate::remote_input::{INJECTED_MARK, UNDO_MARK};
	use std::sync::atomic::{AtomicIsize, Ordering};
	use std::sync::mpsc;
	use std::thread::JoinHandle;
	use std::time::{Duration, Instant};
	use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, POINT, WPARAM};
	use windows::Win32::Graphics::Gdi::{ClientToScreen, ScreenToClient};
	use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
	use windows::Win32::System::Threading::{
		GetCurrentProcessId, GetCurrentThread, GetCurrentThreadId, INFINITE, SetThreadPriority,
		THREAD_PRIORITY_HIGHEST,
	};
	use windows::Win32::UI::Input::{
		GetRawInputData, GetRegisteredRawInputDevices, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE,
		RAWINPUTHEADER, RAWMOUSE, RID_INPUT, RIDEV_INPUTSINK, RIDEV_REMOVE, RIM_TYPEMOUSE,
		RegisterRawInputDevices,
	};
	use windows::Win32::UI::WindowsAndMessaging::{
		CreateWindowExW, DestroyWindow, DispatchMessageW, GetCursorPos, GetForegroundWindow,
		GetSystemMetrics, GetWindowThreadProcessId, HWND_MESSAGE, MSG, MWMO_INPUTAVAILABLE,
		MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, PostThreadMessageW, QS_ALLINPUT,
		SM_SWAPBUTTON, SetCursorPos, WINDOW_EX_STYLE, WINDOW_STYLE, WM_INPUT, WM_QUIT,
		WindowFromPoint,
	};
	use windows::core::w;

	/// Motion goes out at most this often: mice report up to 8000 times a second.
	const GAP: Duration = Duration::from_millis(2);
	/// The mouse stands still after this long.
	const SETTLE: Duration = Duration::from_millis(8);

	/// The device that moved last, 0 while none has.
	static MOVED: AtomicIsize = AtomicIsize::new(0);

	/// The mouse that moved last while a [`RawMouse`] ran, as Windows numbers its input devices.
	pub(crate) fn moved() -> Option<HANDLE> {
		let device = MOVED.load(Ordering::Relaxed);
		(device != 0).then_some(HANDLE(device as _))
	}

	const GENERIC_DESKTOP: u16 = 1;
	const MOUSE: u16 = 2;

	/// The window in front when it is one of this program's.
	fn own_front() -> Option<HWND> {
		// SAFETY: plain queries; a window closing meanwhile only fails them.
		unsafe {
			let window = GetForegroundWindow();
			let mut process = 0;
			GetWindowThreadProcessId(window, Some(&mut process));
			(process == GetCurrentProcessId()).then_some(window)
		}
	}

	/// Whether a window of this program has the keyboard now.
	pub fn in_front() -> bool {
		own_front().is_some()
	}

	/// The pointer in this program's window in front, in its physical pixels: outside it, or on
	/// something of another program's that lies over it, there is none.
	pub fn pointer() -> Option<(i32, i32)> {
		let window = own_front()?;
		let mut at = POINT::default();
		// SAFETY: writes the one point it is given.
		unsafe {
			GetCursorPos(&mut at).ok()?;
			let mut process = 0;
			GetWindowThreadProcessId(WindowFromPoint(at), Some(&mut process));
			if process != GetCurrentProcessId() {
				return None;
			}
			ScreenToClient(window, &mut at)
				.as_bool()
				.then_some((at.x, at.y))
		}
	}

	/// Puts the pointer at (`x`, `y`) of this program's window in front, as [`pointer`] gives it.
	pub fn place((x, y): (i32, i32)) {
		let Some(window) = own_front() else { return };
		let mut at = POINT { x, y };
		// SAFETY: converts one point and moves the pointer there.
		unsafe {
			if ClientToScreen(window, &mut at).as_bool() {
				let _ = SetCursorPos(at.x, at.y);
			}
		}
	}

	pub struct RawMouse {
		thread_id: u32,
		thread: Option<JoinHandle<()>>,
	}

	impl RawMouse {
		/// `events` gets what the mouse did, in order, within about 2 ms, and an empty slice once
		/// it stands still. It must return fast. Windows gives raw mouse input to one window per
		/// process: until this is dropped the window toolkit gets none.
		pub fn start(
			events: impl FnMut(&[MouseEvent]) + Send + 'static,
		) -> Result<Self, &'static str> {
			Self::start_every(GAP, events)
		}

		/// The same without waiting for more: each motion as it comes.
		pub(crate) fn start_at_once(
			events: impl FnMut(&[MouseEvent]) + Send + 'static,
		) -> Result<Self, &'static str> {
			Self::start_every(Duration::ZERO, events)
		}

		fn start_every(
			gap: Duration,
			events: impl FnMut(&[MouseEvent]) + Send + 'static,
		) -> Result<Self, &'static str> {
			let (ready, started) = mpsc::sync_channel(1);
			let thread = std::thread::Builder::new()
				.name("raw-mouse".to_owned())
				.spawn(move || run(gap, events, &ready))
				.map_err(|_| "Could not start the mouse thread")?;
			match started.recv().unwrap_or(Err("The mouse thread stopped")) {
				Ok(thread_id) => Ok(Self {
					thread_id,
					thread: Some(thread),
				}),
				Err(error) => {
					let _ = thread.join();
					Err(error)
				}
			}
		}
	}

	impl Drop for RawMouse {
		fn drop(&mut self) {
			// SAFETY: posts to the thread this RawMouse owns; its window exists, so its queue does.
			let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
			if let Some(thread) = self.thread.take() {
				let _ = thread.join();
			}
		}
	}

	fn register(device: RAWINPUTDEVICE) -> bool {
		// SAFETY: one initialized entry with its documented size.
		unsafe { RegisterRawInputDevices(&[device], size_of::<RAWINPUTDEVICE>() as u32) }.is_ok()
	}

	/// Who gets this process's raw mouse input now.
	pub(super) fn registered() -> Option<RAWINPUTDEVICE> {
		let size = size_of::<RAWINPUTDEVICE>() as u32;
		let mut devices = [RAWINPUTDEVICE::default(); 16];
		let mut count = devices.len() as u32;
		// SAFETY: the buffer holds `count` entries of the size given.
		let found =
			unsafe { GetRegisteredRawInputDevices(Some(devices.as_mut_ptr()), &mut count, size) };
		devices[..(found as usize).min(devices.len())]
			.iter()
			.find(|device| device.usUsagePage == GENERIC_DESKTOP && device.usUsage == MOUSE)
			.copied()
			.filter(|_| found != u32::MAX)
	}

	fn run(
		gap: Duration,
		mut events: impl FnMut(&[MouseEvent]),
		ready: &mpsc::SyncSender<Result<u32, &'static str>>,
	) {
		let before = registered();
		// SAFETY: a message-only window of this thread, destroyed below on the same thread.
		let window = unsafe {
			CreateWindowExW(
				WINDOW_EX_STYLE(0),
				w!("STATIC"),
				w!(""),
				WINDOW_STYLE(0),
				0,
				0,
				0,
				0,
				Some(HWND_MESSAGE),
				None,
				None,
				None,
			)
		};
		let Ok(window) = window else {
			let _ = ready.send(Err("Could not open the mouse window"));
			return;
		};
		if register(RAWINPUTDEVICE {
			usUsagePage: GENERIC_DESKTOP,
			usUsage: MOUSE,
			dwFlags: RIDEV_INPUTSINK,
			hwndTarget: window,
		}) {
			// SAFETY: plain calls on this thread; the timer period is given back below.
			unsafe {
				let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
				timeBeginPeriod(1);
				let _ = ready.send(Ok(GetCurrentThreadId()));
			}
			pump(gap, &mut events);
			// SAFETY: matches the call above.
			unsafe { timeEndPeriod(1) };
			register(before.unwrap_or(RAWINPUTDEVICE {
				usUsagePage: GENERIC_DESKTOP,
				usUsage: MOUSE,
				dwFlags: RIDEV_REMOVE,
				hwndTarget: HWND::default(),
			}));
		} else {
			let _ = ready.send(Err("Windows refused raw mouse input"));
		}
		// SAFETY: the window made above.
		let _ = unsafe { DestroyWindow(window) };
	}

	fn pump(gap: Duration, events: &mut impl FnMut(&[MouseEvent])) {
		let mut pending = Vec::new();
		let mut sent = Instant::now();
		let mut settled = true;
		loop {
			let due = if !pending.is_empty() {
				Some(sent + gap)
			} else {
				(!settled).then(|| sent + SETTLE)
			};
			let wait = due.map_or(INFINITE, |due| {
				due.saturating_duration_since(Instant::now())
					.as_micros()
					.div_ceil(1000) as u32
			});
			let mut message = MSG::default();
			// SAFETY: this thread's own queue and a stack MSG.
			unsafe {
				let _ = MsgWaitForMultipleObjectsEx(None, wait, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
				while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
					match message.message {
						WM_QUIT => return,
						WM_INPUT => read(message.lParam, &mut pending),
						_ => {}
					}
					DispatchMessageW(&message);
				}
			}
			let now = Instant::now();
			let urgent = pending
				.iter()
				.any(|event| !matches!(event, MouseEvent::Motion { .. }));
			if !pending.is_empty() && (urgent || now >= sent + gap) {
				events(&pending);
				pending.clear();
				(sent, settled) = (now, false);
			} else if pending.is_empty() && !settled && now >= sent + SETTLE {
				events(&[]);
				settled = true;
			}
		}
	}

	fn read(handle: LPARAM, events: &mut Vec<MouseEvent>) {
		let mut input = RAWINPUT::default();
		let mut size = size_of::<RAWINPUT>() as u32;
		// SAFETY: the handle of the message being handled, and a buffer of the size given.
		let read = unsafe {
			GetRawInputData(
				HRAWINPUT(handle.0 as _),
				RID_INPUT,
				Some((&raw mut input).cast()),
				&mut size,
				size_of::<RAWINPUTHEADER>() as u32,
			)
		};
		if read == u32::MAX || input.header.dwType != RIM_TYPEMOUSE.0 {
			return;
		}
		// SAFETY: the header says the data is a mouse's; a plain query.
		let (mouse, swapped) = unsafe { (input.data.mouse, GetSystemMetrics(SM_SWAPBUTTON) != 0) };
		// What Leech itself puts in is nobody's hand.
		if (INJECTED_MARK..=UNDO_MARK).contains(&(mouse.ulExtraInformation as usize)) {
			return;
		}
		// Programs that move the pointer come without a device.
		let device = input.header.hDevice.0 as isize;
		if device != 0 && (mouse.lLastX != 0 || mouse.lLastY != 0) {
			MOVED.store(device, Ordering::Relaxed);
		}
		decode(&mouse, swapped, events);
	}

	pub(super) fn decode(mouse: &RAWMOUSE, swapped: bool, events: &mut Vec<MouseEvent>) {
		// MOUSE_MOVE_ABSOLUTE: tablets and virtual machines give places, not motion. They still
		// count as a move, which carries the pointer's place.
		// ponytail: such a device cannot turn the view in a game there; take differences if asked.
		let absolute = mouse.usFlags.0 & 1 != 0;
		if absolute {
			push(events, MouseEvent::Motion { dx: 0, dy: 0 });
		} else if mouse.lLastX != 0 || mouse.lLastY != 0 {
			push(
				events,
				MouseEvent::Motion {
					dx: mouse.lLastX,
					dy: mouse.lLastY,
				},
			);
		}
		// SAFETY: both views of the union are plain integers.
		let (flags, data) = unsafe {
			(
				mouse.Anonymous.Anonymous.usButtonFlags,
				mouse.Anonymous.Anonymous.usButtonData as i16,
			)
		};
		let (first, second) = if swapped {
			(MouseButton::Right, MouseButton::Left)
		} else {
			(MouseButton::Left, MouseButton::Right)
		};
		for (index, button) in [
			first,
			second,
			MouseButton::Middle,
			MouseButton::Back,
			MouseButton::Forward,
		]
		.into_iter()
		.enumerate()
		{
			for (bit, down) in [(1 << (2 * index), true), (2 << (2 * index), false)] {
				if flags & bit != 0 {
					push(events, MouseEvent::Button { button, down });
				}
			}
		}
		// RI_MOUSE_WHEEL and RI_MOUSE_HWHEEL.
		if flags & 0x400 != 0 {
			push(
				events,
				MouseEvent::Wheel {
					dx: 0,
					dy: i32::from(data),
				},
			);
		}
		if flags & 0x800 != 0 {
			push(
				events,
				MouseEvent::Wheel {
					dx: i32::from(data),
					dy: 0,
				},
			);
		}
	}
}

#[cfg(not(target_os = "windows"))]
pub struct RawMouse {
	_private: (),
}

#[cfg(not(target_os = "windows"))]
impl RawMouse {
	pub fn start(
		_events: impl FnMut(&[MouseEvent]) + Send + 'static,
	) -> Result<Self, &'static str> {
		Err("Raw mouse input is available on Windows")
	}
}

#[cfg(not(target_os = "windows"))]
pub fn in_front() -> bool {
	true
}

#[cfg(not(target_os = "windows"))]
pub fn pointer() -> Option<(i32, i32)> {
	None
}

#[cfg(not(target_os = "windows"))]
pub fn place(_at: (i32, i32)) {}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn motion_merges_but_never_across_a_press() {
		let mut events = Vec::new();
		let press = MouseEvent::Button {
			button: MouseButton::Left,
			down: true,
		};
		for event in [
			MouseEvent::Motion { dx: 2, dy: -1 },
			MouseEvent::Motion { dx: 3, dy: 1 },
			press,
			MouseEvent::Motion { dx: 1, dy: 0 },
		] {
			push(&mut events, event);
		}
		assert_eq!(
			events,
			[
				MouseEvent::Motion { dx: 5, dy: 0 },
				press,
				MouseEvent::Motion { dx: 1, dy: 0 }
			]
		);
	}

	#[cfg(target_os = "windows")]
	#[test]
	fn raw_reports_read_as_buttons_and_wheel() {
		use windows::Win32::UI::Input::RAWMOUSE;
		let report = |flags: u16, data: i16, x: i32| {
			let mut mouse = RAWMOUSE {
				lLastX: x,
				..Default::default()
			};
			mouse.Anonymous.Anonymous.usButtonFlags = flags;
			mouse.Anonymous.Anonymous.usButtonData = data as u16;
			mouse
		};
		let decode = |mouse: RAWMOUSE, swapped: bool| {
			let mut events = Vec::new();
			windows_mouse::decode(&mouse, swapped, &mut events);
			events
		};
		let button = |button, down| MouseEvent::Button { button, down };
		assert_eq!(
			decode(report(0x1, 0, 4), false),
			[
				MouseEvent::Motion { dx: 4, dy: 0 },
				button(MouseButton::Left, true)
			]
		);
		assert_eq!(
			decode(report(0x1, 0, 0), true),
			[button(MouseButton::Right, true)]
		);
		assert_eq!(
			decode(report(0x8, 0, 0), false),
			[button(MouseButton::Right, false)]
		);
		assert_eq!(
			decode(report(0x20, 0, 0), false),
			[button(MouseButton::Middle, false)]
		);
		assert_eq!(
			decode(report(0x40, 0, 0), false),
			[button(MouseButton::Back, true)]
		);
		assert_eq!(
			decode(report(0x200, 0, 0), false),
			[button(MouseButton::Forward, false)]
		);
		assert_eq!(
			decode(report(0x400, -120, 0), false),
			[MouseEvent::Wheel { dx: 0, dy: -120 }]
		);
		assert_eq!(
			decode(report(0x800, 120, 0), false),
			[MouseEvent::Wheel { dx: 120, dy: 0 }]
		);
	}

	/// Nudges the pointer there and back, so it runs only on request.
	#[cfg(target_os = "windows")]
	#[test]
	#[ignore = "moves the pointer a little; run by hand on Windows"]
	fn motion_arrives_and_the_toolkit_gets_its_mouse_back() {
		use std::sync::{Arc, Mutex};
		use std::time::{Duration, Instant};
		use windows::Win32::UI::Input::KeyboardAndMouse::{
			INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput,
		};
		let before = windows_mouse::registered().map(|device| device.hwndTarget);
		let seen = Arc::new(Mutex::new(Vec::new()));
		let noted = seen.clone();
		let mouse = RawMouse::start(move |events| {
			noted
				.lock()
				.unwrap()
				.push((Instant::now(), events.to_vec()));
		})
		.unwrap();
		assert_ne!(
			windows_mouse::registered().map(|device| device.hwndTarget),
			before
		);
		let mut sent = Vec::new();
		for dx in [7, -7, 7, -7] {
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
			sent.push(Instant::now());
			// SAFETY: one initialized record of the documented size.
			unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
			std::thread::sleep(Duration::from_millis(40));
		}
		drop(mouse);
		assert_eq!(
			windows_mouse::registered().map(|device| device.hwndTarget),
			before
		);
		let seen = seen.lock().unwrap();
		let motion = seen
			.iter()
			.filter(|(_, events)| !events.is_empty())
			.collect::<Vec<_>>();
		for ((at, events), sent) in motion.iter().zip(&sent) {
			println!("{events:?} after {:?}", at.duration_since(*sent));
		}
		assert_eq!(motion.len(), 4);
		assert_eq!(motion[0].1, [MouseEvent::Motion { dx: 7, dy: 0 }]);
		assert_eq!(seen.len(), 8, "each move is followed by standing still");
	}
}
