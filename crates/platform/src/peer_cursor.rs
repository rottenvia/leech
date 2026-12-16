//! The controller's own pointer on the host's screen during remote control: a small arrow in
//! a click-through window that the screen capture leaves out. The host keeps its cursor and
//! the controller gets a second one; it fades once the controller's mouse rests.
#![allow(unsafe_code)]

use std::time::Duration;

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

/// Premultiplied BGRA pixels of the arrow at `scale` times its 96-dpi size, the bitmap's
/// width and height, and how far in from its top-left corner the tip sits.
fn arrow(scale: f32) -> (Vec<u32>, i32, i32, i32) {
	let scale = scale.clamp(1.0, 4.0);
	let pad = (3.0 * scale).ceil();
	let width = (11.4 * scale + 2.0 * pad).ceil() as i32 + 2;
	let height = (18.9 * scale + 2.0 * pad).ceil() as i32 + 2;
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
	(pixels, width, height, pad as i32)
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

#[cfg(target_os = "windows")]
pub use windows_cursor::PeerCursor;

#[cfg(target_os = "windows")]
mod windows_cursor {
	use super::{FADE_IN, FADE_OUT, IDLE, arrow};
	use std::sync::mpsc;
	use std::thread::JoinHandle;
	use std::time::{Duration, Instant};
	use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, POINT, SIZE, WPARAM};
	use windows::Win32::Graphics::Gdi::{
		AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
		CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC,
		GetDeviceCaps, HDC, HGDIOBJ, LOGPIXELSX, ReleaseDC, SelectObject,
	};
	use windows::Win32::System::Threading::{GetCurrentThreadId, INFINITE};
	use windows::Win32::UI::WindowsAndMessaging::{
		CreateWindowExW, DestroyWindow, DispatchMessageW, HWND_TOPMOST, MSG, MWMO_INPUTAVAILABLE,
		MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, PostThreadMessageW, QS_ALLINPUT,
		SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
		SetWindowDisplayAffinity, SetWindowPos, ShowWindow, ULW_ALPHA, UpdateLayeredWindow,
		WDA_EXCLUDEFROMCAPTURE, WM_APP, WM_QUIT, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
		WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
	};
	use windows::core::w;

	const PLACE: u32 = WM_APP;
	const HIDE: u32 = WM_APP + 1;
	/// Animation steps while it shows or fades.
	const FRAME: Duration = Duration::from_millis(16);
	/// Back above windows that came to the front at most this often while it moves.
	const TOP_EVERY: Duration = Duration::from_millis(500);

	/// The arrow's window and its thread; dropping it takes the arrow away.
	pub struct PeerCursor {
		pub(super) thread_id: u32,
		thread: Option<JoinHandle<()>>,
		last: Option<(i32, i32)>,
	}

	impl PeerCursor {
		pub fn start() -> Option<Self> {
			let (ready, started) = mpsc::sync_channel(1);
			let thread = std::thread::Builder::new()
				.name("peer-cursor".to_owned())
				.spawn(move || run(&ready))
				.ok()?;
			match started.recv() {
				Ok(Some(thread_id)) => Some(Self {
					thread_id,
					thread: Some(thread),
					last: None,
				}),
				_ => {
					let _ = thread.join();
					None
				}
			}
		}

		/// Puts the tip on this virtual-desktop pixel; `None` takes it away at once.
		pub fn place(&mut self, at: Option<(i32, i32)>) {
			if at == self.last {
				return;
			}
			self.last = at;
			let (message, x, y) = match at {
				Some((x, y)) => (PLACE, x, y),
				None => (HIDE, 0, 0),
			};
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
			// SAFETY: as in place.
			let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
			if let Some(thread) = self.thread.take() {
				let _ = thread.join();
			}
		}
	}

	struct Layer {
		window: HWND,
		screen: HDC,
		memory: HDC,
		old: HGDIOBJ,
		bitmap: HGDIOBJ,
		size: SIZE,
		tip: i32,
	}

	impl Layer {
		/// Shows the arrow with its tip at `at` and this opacity.
		fn show(&self, at: (i32, i32), alpha: f32) {
			let blend = BLENDFUNCTION {
				BlendOp: AC_SRC_OVER as u8,
				BlendFlags: 0,
				SourceConstantAlpha: (alpha.clamp(0.0, 1.0) * 255.0).round() as u8,
				AlphaFormat: AC_SRC_ALPHA as u8,
			};
			let place = POINT {
				x: at.0 - self.tip,
				y: at.1 - self.tip,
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

	fn layer() -> Option<Layer> {
		// SAFETY: a window of this thread and GDI objects that Layer releases on drop. The DIB
		// is written through the pointer Windows hands back, within its stated size.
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
			// The controller sees the host's screen already; their own arrow stays out of it.
			let _ = SetWindowDisplayAffinity(window, WDA_EXCLUDEFROMCAPTURE);
			let screen = GetDC(None);
			let dpi = GetDeviceCaps(Some(screen), LOGPIXELSX).max(96);
			let (pixels, width, height, tip) = arrow(dpi as f32 / 96.0);
			let info = BITMAPINFO {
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
			};
			let mut bits = std::ptr::null_mut();
			let Ok(bitmap) =
				CreateDIBSection(Some(screen), &info, DIB_RGB_COLORS, &mut bits, None, 0)
			else {
				ReleaseDC(None, screen);
				let _ = DestroyWindow(window);
				return None;
			};
			std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits.cast::<u32>(), pixels.len());
			let memory = CreateCompatibleDC(Some(screen));
			let bitmap = HGDIOBJ(bitmap.0);
			let old = SelectObject(memory, bitmap);
			Some(Layer {
				window,
				screen,
				memory,
				old,
				bitmap,
				size: SIZE {
					cx: width,
					cy: height,
				},
				tip,
			})
		}
	}

	fn run(ready: &mpsc::SyncSender<Option<u32>>) {
		let Some(layer) = layer() else {
			let _ = ready.send(None);
			return;
		};
		let mut message = MSG::default();
		// SAFETY: makes this thread's queue before anyone posts to it.
		unsafe {
			let _ = PeekMessageW(&mut message, None, 0, 0, PM_REMOVE);
			let _ = ready.send(Some(GetCurrentThreadId()));
		}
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
						_ => {
							DispatchMessageW(&message);
						}
					}
				}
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
						// SAFETY: this thread's window.
						unsafe {
							let _ = SetWindowPos(
								layer.window,
								Some(HWND_TOPMOST),
								0,
								0,
								0,
								0,
								SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
							);
							if !shown {
								let _ = ShowWindow(layer.window, SW_SHOWNOACTIVATE);
							}
						}
						(shown, topped) = (true, Instant::now());
					}
				}
				_ if shown => {
					// SAFETY: this thread's window.
					unsafe {
						let _ = ShowWindow(layer.window, SW_HIDE);
					}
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
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Shows the arrow on this screen for a moment. With `LEECH_SHOW_ARROW` set it stays in
	/// screenshots for four seconds.
	#[cfg(target_os = "windows")]
	#[test]
	#[ignore = "draws on this screen"]
	#[allow(unsafe_code)]
	fn the_arrow_shows_where_it_is_put_and_fades_when_it_rests() {
		use windows::Win32::Foundation::{HWND, LPARAM, RECT};
		use windows::Win32::UI::WindowsAndMessaging::{
			EnumThreadWindows, GetWindowRect, IsWindowVisible, SetWindowDisplayAffinity, WDA_NONE,
		};
		use windows::core::BOOL;
		unsafe extern "system" fn first(window: HWND, found: LPARAM) -> BOOL {
			// SAFETY: the pointer passed below, to a live HWND.
			unsafe { *(found.0 as *mut HWND) = window };
			BOOL(0)
		}
		let mut cursor = PeerCursor::start().expect("the arrow's window opens");
		let place = (400, 300);
		cursor.place(Some(place));
		std::thread::sleep(Duration::from_millis(300));
		let mut window = HWND::default();
		let mut rect = RECT::default();
		// SAFETY: the thread's own windows, and a stack HWND and RECT.
		unsafe {
			let _ = EnumThreadWindows(
				cursor.thread_id,
				Some(first),
				LPARAM((&raw mut window) as isize),
			);
			assert!(IsWindowVisible(window).as_bool());
			GetWindowRect(window, &mut rect).expect("its place");
		}
		let (_, width, _, tip) = arrow(1.0);
		assert!(rect.right - rect.left >= width);
		let tip = (rect.right - rect.left) * tip / width;
		assert!((rect.left + tip - place.0).abs() <= 1 && (rect.top + tip - place.1).abs() <= 1);
		if std::env::var_os("LEECH_SHOW_ARROW").is_some() {
			// SAFETY: as above.
			unsafe {
				let _ = SetWindowDisplayAffinity(window, WDA_NONE);
			}
			cursor.place(Some((401, 300)));
			std::thread::sleep(Duration::from_secs(2));
			cursor.place(Some((400, 300)));
			std::thread::sleep(Duration::from_secs(2));
		}
		std::thread::sleep(IDLE + Duration::from_millis(600));
		// SAFETY: as above.
		assert!(!unsafe { IsWindowVisible(window) }.as_bool());
		drop(cursor);
	}

	#[test]
	fn the_arrow_is_pink_inside_white_at_the_rim_and_clear_around() {
		let (pixels, width, height, tip) = arrow(1.0);
		let at = |x: i32, y: i32| pixels[(y * width + x) as usize];
		assert_eq!(pixels.len(), (width * height) as usize);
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
		let (_, wide, tall, _) = arrow(2.0);
		assert!(wide > width && tall > height);
	}
}
