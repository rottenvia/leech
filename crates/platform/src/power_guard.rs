//! Whoever controls this PC may use it, not turn it off: a shutdown, restart or sign-out right
//! after their click or key is refused, and so is their click on the Start menu's power button.
#![allow(unsafe_code)]
use crate::peer_cursor::clock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// So long their last click or key stands behind a shutdown.
const BEHIND: u64 = 60_000;

/// When the controller and this PC's own hand last pressed something, as [`clock`] milliseconds;
/// 0 never.
static THEIRS: AtomicU64 = AtomicU64::new(0);
static OWN: AtomicU64 = AtomicU64::new(0);
/// A shutdown was refused since [`take_refused`].
static REFUSED: AtomicBool = AtomicBool::new(false);

/// The controller, or this PC's own hand, pressed a button or key.
pub(crate) fn pressed(by_controller: bool) {
	let when = if by_controller { &THEIRS } else { &OWN };
	when.store(clock(), Ordering::Release);
}

/// The controller stands behind what happens now: they pressed something last, and lately.
fn theirs() -> bool {
	let theirs = THEIRS.load(Ordering::Acquire);
	theirs > OWN.load(Ordering::Acquire) && clock().saturating_sub(theirs) < BEHIND
}

/// A shutdown was refused since the last call.
pub(crate) fn take_refused() -> bool {
	REFUSED.swap(false, Ordering::AcqRel)
}

/// Whether an element of the Start menu with this id and class is, or lies in, its power button.
/// Names are translated, these are not. "Power" alone is also PowerShell and PowerPoint.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn is_power(id: &str, class: &str) -> bool {
	["PowerButton", "PowerOption"].iter().any(|start| {
		id.starts_with(start) || class.trim_start_matches("StartDocked.").starts_with(start)
	})
}

#[cfg(target_os = "windows")]
pub use windows_guard::PowerGuard;
#[cfg(target_os = "windows")]
pub(crate) use windows_guard::{power_button, power_focused};

#[cfg(target_os = "windows")]
mod windows_guard {
	use super::{REFUSED, is_power, theirs};
	use std::sync::atomic::Ordering;
	use std::sync::{Mutex, PoisonError, mpsc};
	use std::thread::JoinHandle;
	use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
	use windows::Win32::System::Com::{
		CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
	};
	use windows::Win32::System::LibraryLoader::GetModuleHandleW;
	use windows::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy};
	use windows::Win32::System::Threading::{
		GetCurrentThreadId, GetProcessShutdownParameters, SetProcessShutdownParameters,
	};
	use windows::Win32::UI::Accessibility::{
		CUIAutomation8, IUIAutomation, IUIAutomation2, IUIAutomationElement,
	};
	use windows::Win32::UI::WindowsAndMessaging::{
		CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, ENDSESSION_CRITICAL,
		GetMessageW, MSG, PostThreadMessageW, RegisterClassW, SW_SHOWNA, ShowWindow,
		UnregisterClassW, WM_ENDSESSION, WM_QUERYENDSESSION, WM_QUIT, WNDCLASSW, WS_EX_LAYERED,
		WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
	};
	use windows::core::{HSTRING, Interface, PCWSTR, w};

	const CLASS: PCWSTR = w!("LeechPowerGuard");
	/// Windows asks the programs with the highest number first, before any other has closed.
	const FIRST: u32 = 0x3FF;
	/// How far up from the element under the pointer the power button is looked for.
	const UP: usize = 6;

	/// What the screen says on which Windows lists who stops the shutdown.
	static REASON: Mutex<String> = Mutex::new(String::new());

	/// Refuses to turn this PC off for the controller while it lives.
	pub struct PowerGuard {
		thread_id: u32,
		/// For the test to ask it what Windows would.
		#[cfg_attr(not(test), allow(dead_code))]
		pub(super) window: isize,
		thread: Option<JoinHandle<()>>,
		order: Option<(u32, u32)>,
	}

	impl PowerGuard {
		/// `reason` is what this PC's own user reads when the controller tried to turn it off.
		pub fn start(reason: String) -> Option<Self> {
			*REASON.lock().unwrap_or_else(PoisonError::into_inner) = reason;
			let (ready, started) = mpsc::sync_channel(1);
			let thread = std::thread::Builder::new()
				.name("power-guard".to_owned())
				.spawn(move || run(&ready))
				.ok()?;
			let Ok(Some((thread_id, window))) = started.recv() else {
				let _ = thread.join();
				return None;
			};
			let (mut level, mut flags) = (0, 0);
			// SAFETY: writes the two numbers it is given; plain values otherwise.
			let order = unsafe {
				GetProcessShutdownParameters(&mut level, &mut flags)
					.and_then(|()| SetProcessShutdownParameters(FIRST, 0))
			}
			.is_ok()
			.then_some((level, flags));
			Some(Self {
				thread_id,
				window,
				thread: Some(thread),
				order,
			})
		}
	}

	impl Drop for PowerGuard {
		fn drop(&mut self) {
			// SAFETY: posts to the thread this guard owns; plain values otherwise.
			unsafe {
				let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
				if let Some((level, flags)) = self.order {
					let _ = SetProcessShutdownParameters(level, flags);
				}
			}
			if let Some(thread) = self.thread.take() {
				let _ = thread.join();
			}
		}
	}

	fn run(ready: &mpsc::SyncSender<Option<(u32, isize)>>) {
		// SAFETY: a class and a window of this thread, both gone before it ends. Windows closes a
		// program that refuses without a visible window, and Leech's own may be in the tray: this
		// one counts as visible, but lies off every screen and has nothing drawn.
		unsafe {
			let module = GetModuleHandleW(PCWSTR::null())
				.map(Into::into)
				.unwrap_or_default();
			let class = WNDCLASSW {
				lpfnWndProc: Some(procedure),
				hInstance: module,
				lpszClassName: CLASS,
				..Default::default()
			};
			RegisterClassW(&class);
			let window = CreateWindowExW(
				WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT,
				CLASS,
				w!("Leech"),
				WS_POPUP,
				-32000,
				-32000,
				1,
				1,
				None,
				None,
				Some(module),
				None,
			);
			let Ok(window) = window else {
				let _ = ready.send(None);
				return;
			};
			let _ = ShowWindow(window, SW_SHOWNA);
			let _ = ready.send(Some((GetCurrentThreadId(), window.0 as isize)));
			let mut message = MSG::default();
			while GetMessageW(&mut message, None, 0, 0).0 > 0 {
				DispatchMessageW(&message);
			}
			let _ = DestroyWindow(window);
			let _ = UnregisterClassW(CLASS, Some(module));
		}
	}

	unsafe extern "system" fn procedure(
		window: HWND,
		message: u32,
		wparam: WPARAM,
		lparam: LPARAM,
	) -> LRESULT {
		match message {
			// One that is forced, as with an empty battery, cannot be refused.
			WM_QUERYENDSESSION if theirs() && lparam.0 as u32 & ENDSESSION_CRITICAL == 0 => {
				let reason = HSTRING::from(
					REASON
						.lock()
						.unwrap_or_else(PoisonError::into_inner)
						.as_str(),
				);
				REFUSED.store(true, Ordering::Release);
				// SAFETY: this thread's own window and a string that outlives the call.
				let _ = unsafe { ShutdownBlockReasonCreate(window, &reason) };
				LRESULT(0)
			}
			WM_ENDSESSION => {
				// SAFETY: this thread's own window.
				let _ = unsafe { ShutdownBlockReasonDestroy(window) };
				LRESULT(0)
			}
			// SAFETY: forwards this call's own arguments.
			_ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
		}
	}

	/// Whether the Start menu's power button is at `at`. Asks the Start menu itself, so only when
	/// a press goes there.
	pub(crate) fn power_button(at: (i32, i32)) -> bool {
		// SAFETY: a COM call on this thread's own interface.
		is_or_in(|ask| unsafe { ask.ElementFromPoint(POINT { x: at.0, y: at.1 }) })
	}

	/// The same for the keyboard: whether the power button is what Enter would press.
	pub(crate) fn power_focused() -> bool {
		// SAFETY: a COM call on this thread's own interface.
		is_or_in(|ask| unsafe { ask.GetFocusedElement() })
	}

	fn is_or_in(
		find: impl Fn(&IUIAutomation) -> windows::core::Result<IUIAutomationElement>,
	) -> bool {
		thread_local!(static ASK: Option<IUIAutomation> = automation());
		ASK.with(|ask| {
			let Some(ask) = ask else { return false };
			// SAFETY: COM calls on this thread's own interface, in the apartment it was made in.
			unsafe {
				let Ok(walker) = ask.RawViewWalker() else {
					return false;
				};
				let mut element = find(ask).ok();
				for _ in 0..UP {
					let Some(here) = element else { return false };
					if named(&here) {
						return true;
					}
					element = walker.GetParentElement(&here).ok();
				}
			}
			false
		})
	}

	fn named(element: &IUIAutomationElement) -> bool {
		// SAFETY: plain property reads on a live interface.
		let (id, class) = unsafe { (element.CurrentAutomationId(), element.CurrentClassName()) };
		is_power(
			&id.map(|id| id.to_string()).unwrap_or_default(),
			&class.map(|class| class.to_string()).unwrap_or_default(),
		)
	}

	fn automation() -> Option<IUIAutomation> {
		// SAFETY: joins this thread to the multithreaded apartment for its lifetime; a thread that
		// is in another one already keeps it.
		unsafe {
			let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
			let ask: IUIAutomation2 =
				CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).ok()?;
			// The controller's input waits for the answer.
			let _ = ask.SetConnectionTimeout(200);
			let _ = ask.SetTransactionTimeout(200);
			ask.cast().ok()
		}
	}
}

/// Elsewhere nothing controls this PC.
#[cfg(not(target_os = "windows"))]
pub struct PowerGuard;

#[cfg(not(target_os = "windows"))]
impl PowerGuard {
	pub fn start(_reason: String) -> Option<Self> {
		None
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_the_power_button_counts() {
		assert!(is_power("PowerButton", "Button"));
		assert!(is_power("", "StartDocked.PowerOptionsView"));
		assert!(is_power("PowerOptionUpdateMenuFlyoutItem", ""));
		for app in [
			"Microsoft.Office.POWERPNT.EXE.15",
			r"{1AC14E77}\WindowsPowerShell\v1.0\powershell.exe",
			"Microsoft.PowerToysWin32",
			"",
		] {
			assert!(!is_power(app, "ListViewItem"), "{app}");
		}
	}

	/// Asks only this test's own window, as Windows asks every program before it turns off.
	#[cfg(target_os = "windows")]
	#[test]
	fn a_shutdown_is_refused_only_right_after_the_controllers_own_press() {
		use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
		use windows::Win32::UI::WindowsAndMessaging::{
			ENDSESSION_CRITICAL, SendMessageW, WM_ENDSESSION, WM_QUERYENDSESSION,
		};
		let guard = PowerGuard::start("Test".to_owned()).expect("the guard");
		let window = HWND(guard.window as _);
		// SAFETY: a plain query about this process's own window.
		assert!(
			unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(window) }.as_bool()
		);
		let may = |flags: u32| {
			// SAFETY: a question to this process's own hidden window, and its answer.
			unsafe {
				let answer = SendMessageW(
					window,
					WM_QUERYENDSESSION,
					None,
					Some(LPARAM(flags as isize)),
				);
				SendMessageW(window, WM_ENDSESSION, Some(WPARAM(0)), None);
				answer.0 != 0
			}
		};
		assert!(may(0) && !take_refused(), "nobody controls this PC");
		std::thread::sleep(std::time::Duration::from_millis(3));
		pressed(true);
		assert!(!may(0) && take_refused() && !take_refused());
		assert!(may(ENDSESSION_CRITICAL), "one that is forced");
		std::thread::sleep(std::time::Duration::from_millis(3));
		pressed(false);
		assert!(may(0) && !take_refused(), "this PC's own hand pressed last");
	}
}
