use super::{
	MAX_FRAME_HEIGHT, MAX_FRAME_WIDTH, MAX_RAW_BYTES, MAX_SOURCE_HEIGHT, MAX_SOURCE_WIDTH,
	MAX_SOURCES, bounded_name,
};
use crate::screen::latest::Sender as SyncSender;
use crate::screen::{AudioChunk, RawFrame, Settings as CaptureSettings, Source, SourceId, gpu};
use std::sync::{
	Arc, Mutex,
	atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
	COLORREF, CloseHandle, FILETIME, HANDLE, HWND, LPARAM, POINT, RECT, STILL_ACTIVE,
};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D};
use windows::Win32::Graphics::Gdi::{
	GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL, MONITORINFO,
	MonitorFromRect, MonitorFromWindow, RDW_ALLCHILDREN, RDW_ERASE, RDW_FRAME, RDW_INVALIDATE,
	RedrawWindow,
};
use windows::Win32::System::Threading::{
	GetCurrentProcess, GetCurrentProcessId, GetExitCodeProcess, GetProcessTimes, OpenProcess,
	PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
	EnumWindows, GA_ROOT, GW_OWNER, GWL_EXSTYLE, GetAncestor, GetClassNameW, GetForegroundWindow,
	GetLayeredWindowAttributes, GetPropW, GetWindow, GetWindowLongPtrW, GetWindowPlacement,
	GetWindowRect, HWND_NOTOPMOST, HWND_TOPMOST, IsIconic, IsWindow,
	LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, RemovePropW, SW_MAXIMIZE, SW_SHOWMINNOACTIVE,
	SW_SHOWNOACTIVATE, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
	SetLayeredWindowAttributes, SetPropW, SetWindowLongPtrW, SetWindowPlacement, SetWindowPos,
	ShowWindowAsync, WINDOWPLACEMENT, WPF_RESTORETOMAXIMIZED, WS_EX_APPWINDOW, WS_EX_LAYERED,
	WS_EX_NOACTIVATE, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WindowFromPoint,
};
use windows::core::{BOOL, PCWSTR, w};
use windows_capture::{
	capture::{CaptureControl, Context, GraphicsCaptureApiHandler},
	dxgi_duplication_api::{DxgiDuplicationApi, DxgiDuplicationFormat, Error as DuplicationError},
	frame::Frame,
	graphics_capture_api::{GraphicsCaptureApi, InternalCaptureControl},
	monitor::Monitor,
	settings::{
		ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
		MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
	},
	window::Window,
};

#[path = "audio_windows.rs"]
mod audio;

fn monitor_id(monitor: &Monitor) -> u64 {
	u64::try_from(monitor.as_raw_hmonitor() as usize).unwrap_or(0)
}

fn window_id(window: &Window) -> u64 {
	u64::try_from(window.as_raw_hwnd() as usize).unwrap_or(0)
}

pub(crate) fn sources() -> Result<Vec<Source>, &'static str> {
	let mut sources = Vec::with_capacity(MAX_SOURCES);
	for monitor in Monitor::enumerate().map_err(|_| "Displays could not be enumerated")? {
		let (Ok(width), Ok(height)) = (monitor.width(), monitor.height()) else {
			continue;
		};
		if width == 0 || height == 0 || width > MAX_SOURCE_WIDTH || height > MAX_SOURCE_HEIGHT {
			continue;
		}
		let name = monitor
			.name()
			.or_else(|_| monitor.device_string())
			.unwrap_or_else(|_| "Display".to_owned());
		sources.push(Source {
			id: SourceId::Display(monitor_id(&monitor)),
			name: bounded_name(name),
		});
		if sources.len() == MAX_SOURCES {
			return Ok(sources);
		}
	}

	for window in Window::enumerate().map_err(|_| "Windows could not be enumerated")? {
		let Ok(title) = window.title() else {
			continue;
		};
		let (Ok(width), Ok(height)) = (window.width(), window.height()) else {
			continue;
		};
		let (Ok(width), Ok(height)) = (u32::try_from(width), u32::try_from(height)) else {
			continue;
		};
		if title.trim().is_empty()
			|| width == 0
			|| height == 0
			|| width > MAX_SOURCE_WIDTH
			|| height > MAX_SOURCE_HEIGHT
		{
			continue;
		}
		sources.push(Source {
			id: SourceId::Window(window_id(&window)),
			name: bounded_name(title),
		});
		if sources.len() == MAX_SOURCES {
			break;
		}
	}
	Ok(sources)
}

#[derive(Clone)]
struct Flags {
	frames: SyncSender,
	stop: Arc<AtomicBool>,
	pending: Arc<AtomicBool>,
	next_frame: Instant,
	interval: Duration,
	/// Shortest time between two pictures from Windows, whose own is about 16 ms.
	gap: Option<Duration>,
	/// Shared with the encoder: send GPU pictures while set.
	gpu: Arc<AtomicBool>,
	/// GPU pictures have no pixels for the encoder thread to preview, so capture publishes it.
	preview: Arc<Mutex<Option<image::RgbaImage>>>,
	next_preview: Instant,
	last_picture: Instant,
	/// Stream picture size.
	output: (u32, u32),
}

/// Pacing, conversion and hand-off to the encoder, shared by window capture and display
/// duplication. Each backend owns one, with a converter on its own device.
struct Sink(Flags, Option<gpu::Converter>);

impl Sink {
	fn new(mut flags: Flags) -> Self {
		flags.next_frame = Instant::now();
		Self(flags, None)
	}

	/// Whether a picture arriving now is delivered. GPU pictures always are: the encoder
	/// paces them and takes the newest, so the last change before a still screen is never
	/// lost. Copies through memory are paced here, and wait for the encoder's single picture.
	// ponytail: an early picture on the memory path is dropped, so its change shows with the
	// next one; that path is the fallback for GPUs that cannot convert.
	fn admit(&mut self) -> bool {
		crate::stream_log::add(crate::stream_log::Count::Captured, 1);
		let now = Instant::now();
		let gpu = self.0.gpu.load(Ordering::Acquire);
		if now + Duration::from_millis(2) < self.0.next_frame {
			return gpu;
		}
		if !gpu && self.0.pending.swap(true, Ordering::AcqRel) {
			crate::stream_log::add(crate::stream_log::Count::CaptureBusy, 1);
			return false;
		}
		self.0.next_frame = (self.0.next_frame + self.0.interval).max(now + self.0.interval / 2);
		true
	}

	/// Stops the share on a picture outside the capture bounds.
	fn check(&self, width: u32, height: u32) -> Result<(), &'static str> {
		let fits = (width as usize)
			.checked_mul(4)
			.and_then(|row| row.checked_mul(height as usize))
			.is_some_and(|len| len <= MAX_RAW_BYTES);
		if fits && crate::screen::fits_capture(width, height) {
			return Ok(());
		}
		self.0.stop.store(true, Ordering::Release);
		Err("Captured frame exceeds the 4K limit")
	}

	/// Sends a GPU picture while the encoder reads them. `false` means this picture still needs
	/// the memory path: GPU pictures are off, or just failed and are off from now on.
	fn try_surface(
		&mut self,
		bound: Option<(ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D)>,
		input: (u32, u32),
	) -> bool {
		if !self.0.gpu.load(Ordering::Acquire) {
			return false;
		}
		let result = bound.ok_or("Captured frame could not be bound").and_then(
			|(device, context, texture)| self.send_surface(device, context, &texture, input),
		);
		match result {
			Ok(sent) => {
				if !sent {
					self.0.pending.store(false, Ordering::Release);
				}
				true
			}
			// The memory path carries the stream from here on.
			Err(error) => {
				crate::stream_log::event(format_args!(
					"capture: {error}; copying pictures through memory"
				));
				self.0.gpu.store(false, Ordering::Release);
				false
			}
		}
	}

	/// Send the picture scaled to NV12 in video memory. `Ok(false)` drops it while the encoder
	/// still holds every pooled picture.
	fn send_surface(
		&mut self,
		device: ID3D11Device,
		context: ID3D11DeviceContext,
		texture: &ID3D11Texture2D,
		input: (u32, u32),
	) -> Result<bool, &'static str> {
		if self
			.1
			.as_ref()
			.is_none_or(|converter| converter.input() != input)
		{
			self.1 = None;
			self.1 = Some(gpu::Converter::new(device, context, input, self.0.output)?);
		}
		let converter = self.1.as_mut().expect("GPU screen converter");
		// The copy queued last time is usually done by the next picture. Capture delivers
		// pictures only when the screen changes, so with sparse pictures that next one may be
		// seconds away: read this copy at once instead, the GPU being idle then anyway.
		let now = Instant::now();
		let sparse = now.duration_since(self.0.last_picture) >= Duration::from_millis(50);
		self.0.last_picture = now;
		let mut image = converter.read_preview(Duration::ZERO);
		if now >= self.0.next_preview {
			self.0.next_preview = now + crate::screen::PREVIEW_INTERVAL;
			converter.queue_preview(texture);
			if sparse {
				image = converter.read_preview(Duration::from_millis(5)).or(image);
			}
		}
		if let Some(image) = image
			&& let Ok(mut slot) = self.0.preview.try_lock()
		{
			*slot = Some(image);
		}
		let Some(surface) = converter.convert(texture)? else {
			crate::stream_log::add(crate::stream_log::Count::CapturePool, 1);
			return Ok(false);
		};
		Ok(self
			.0
			.frames
			.try_send(RawFrame {
				width: self.0.output.0,
				height: self.0.output.1,
				stride: 0,
				data: Vec::new(),
				surface: Some(surface),
			})
			.is_ok())
	}

	/// Copies a mapped BGRA picture into memory for the encoder.
	fn send_pixels(
		&mut self,
		(width, height): (u32, u32),
		stride: usize,
		source: &[u8],
	) -> Result<(), &'static str> {
		self.1 = None;
		let row_bytes = width as usize * 4;
		let Some(source_len) = stride.checked_mul(height as usize) else {
			self.0.stop.store(true, Ordering::Release);
			return Err("Captured frame stride is invalid");
		};
		if stride < row_bytes || source_len > MAX_RAW_BYTES {
			self.0.stop.store(true, Ordering::Release);
			return Err("Captured frame stride exceeds the 4K limit");
		}
		if source.len() < source_len {
			self.0.stop.store(true, Ordering::Release);
			return Err("Captured frame buffer is incomplete");
		}
		let mut data = Vec::with_capacity(row_bytes * height as usize);
		for row in source[..source_len].chunks_exact(stride) {
			data.extend_from_slice(&row[..row_bytes]);
		}
		if self
			.0
			.frames
			.try_send(RawFrame {
				width,
				height,
				stride: row_bytes,
				data,
				surface: None,
			})
			.is_err()
		{
			self.0.pending.store(false, Ordering::Release);
		}
		Ok(())
	}
}

/// Rebinds windows-capture's COM objects (its own windows-rs version) to ours.
#[allow(unsafe_code)]
fn bind<D, C, T>(
	device: &D,
	context: &C,
	texture: &T,
) -> Option<(ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D)> {
	// SAFETY: windows-capture's objects are these same COM interfaces in its windows-rs.
	unsafe {
		Some((
			gpu::rebind(device)?,
			gpu::rebind(context)?,
			gpu::rebind(texture)?,
		))
	}
}

struct Handler(Sink);

impl GraphicsCaptureApiHandler for Handler {
	type Flags = Flags;
	type Error = &'static str;

	fn new(context: Context<Self::Flags>) -> Result<Self, Self::Error> {
		Ok(Self(Sink::new(context.flags)))
	}

	fn on_frame_arrived(
		&mut self,
		frame: &mut Frame,
		control: InternalCaptureControl,
	) -> Result<(), Self::Error> {
		let sink = &mut self.0;
		if sink.0.stop.load(Ordering::Acquire) {
			control.stop();
			return Ok(());
		}
		if !sink.admit() {
			return Ok(());
		}
		let size = (frame.width(), frame.height());
		if let Err(error) = sink.check(size.0, size.1) {
			control.stop();
			return Err(error);
		}
		let bound = bind(
			frame.device(),
			frame.device_context(),
			frame.as_raw_texture(),
		);
		if sink.try_surface(bound, size) {
			return Ok(());
		}
		let mut buffer = frame.buffer().map_err(|_| {
			sink.0.stop.store(true, Ordering::Release);
			"Captured frame could not be read"
		})?;
		let stride = buffer.row_pitch() as usize;
		sink.send_pixels(size, stride, buffer.as_raw_buffer())
	}

	fn on_closed(&mut self) -> Result<(), Self::Error> {
		self.0.0.stop.store(true, Ordering::Release);
		Ok(())
	}
}

/// Desktop duplication of the display a fullscreen game fills. A game in fullscreen skips the
/// desktop compositor, so window and display capture get almost no pictures of it, while
/// duplication reads what the display shows. It carries no cursor.
struct Duplication {
	monitor: isize,
	api: DxgiDuplicationApi,
	sink: Sink,
}

impl Duplication {
	fn open(monitor: isize, flags: Flags) -> Result<Self, DuplicationError> {
		let api = DxgiDuplicationApi::new_options(
			Monitor::from_raw_hmonitor(monitor as *mut _),
			&[DxgiDuplicationFormat::Bgra8],
		)?;
		Ok(Self {
			monitor,
			api,
			sink: Sink::new(flags),
		})
	}

	/// Delivers a new picture of the display, if there is one, without waiting for it. A
	/// waiting AcquireNextFrame holds the device the encoder reads pictures through: a
	/// fullscreen video then encoded at 4-8 fps, 100-190 ms a picture, with the GPU idle.
	fn pump(&mut self) -> Result<(), DuplicationError> {
		let Self { api, sink, .. } = self;
		let mut frame = match api.acquire_next_frame(0) {
			Ok(frame) => frame,
			Err(DuplicationError::Timeout) => return Ok(()),
			Err(error) => return Err(error),
		};
		// A cursor move alone repeats the last picture.
		if frame.frame_info().LastPresentTime == 0 || !sink.admit() {
			return Ok(());
		}
		let size = (frame.width(), frame.height());
		if sink.check(size.0, size.1).is_err() {
			return Ok(());
		}
		let bound = bind(frame.device(), frame.device_context(), frame.texture());
		if sink.try_surface(bound, size) {
			return Ok(());
		}
		let mut buffer = frame.buffer()?;
		let stride = buffer.row_pitch() as usize;
		if let Err(error) = sink.send_pixels(size, stride, buffer.as_raw_buffer()) {
			crate::stream_log::event(format_args!("capture: {error}"));
		}
		Ok(())
	}

	/// How long to sleep before looking again: until pacing admits the next picture, and
	/// at least 1 ms. Pictures arriving meanwhile wait in the duplication as one.
	fn idle(&self) -> Duration {
		self.sink
			.0
			.next_frame
			.saturating_duration_since(Instant::now() + Duration::from_millis(2))
			.max(Duration::from_millis(1))
	}
}

#[allow(unsafe_code)] // Win32 window and display queries.
fn monitor_rect(monitor: HMONITOR) -> Option<RECT> {
	let mut info = MONITORINFO {
		cbSize: size_of::<MONITORINFO>() as u32,
		..Default::default()
	};
	// SAFETY: A plain query with a correctly sized out structure.
	unsafe { GetMonitorInfoW(monitor, &mut info) }
		.as_bool()
		.then_some(info.rcMonitor)
}

#[allow(unsafe_code)] // Win32 window and display queries.
fn window_rect(window: HWND) -> Option<RECT> {
	let mut rect = RECT::default();
	// SAFETY: A plain query of a window handle that may already be gone.
	unsafe { GetWindowRect(window, &mut rect) }
		.ok()
		.map(|()| rect)
}

fn covers(outer: RECT, inner: RECT) -> bool {
	outer.left <= inner.left
		&& outer.top <= inner.top
		&& outer.right >= inner.right
		&& outer.bottom >= inner.bottom
		&& inner.right > inner.left
		&& inner.bottom > inner.top
}

/// The top-level window drawn at five points spread over `area`, when it is one window.
#[allow(unsafe_code)] // Win32 window and display queries.
fn window_on_top(area: RECT) -> Option<HWND> {
	let (width, height) = (area.right - area.left, area.bottom - area.top);
	let inset = (width.min(height) / 8).max(1);
	let points = [
		(area.left + width / 2, area.top + height / 2),
		(area.left + inset, area.top + inset),
		(area.right - inset, area.top + inset),
		(area.left + inset, area.bottom - inset),
		(area.right - inset, area.bottom - inset),
	];
	let mut found = None;
	for (x, y) in points {
		// SAFETY: Plain hit tests on screen coordinates.
		let root = unsafe { GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOT) };
		if root.is_invalid() || found.is_some_and(|window| window != root) {
			return None;
		}
		found = Some(root);
	}
	found
}

/// The desktop's own wallpaper and icon windows also cover a whole display.
#[allow(unsafe_code)] // Win32 window and display queries.
fn is_desktop(window: HWND) -> bool {
	let mut class = [0_u16; 16];
	// SAFETY: Reads at most the buffer length.
	let len = unsafe { GetClassNameW(window, &mut class) }.max(0) as usize;
	matches!(
		String::from_utf16_lossy(&class[..len]).as_str(),
		"WorkerW" | "Progman"
	)
}

/// The display `window` fills completely: a fullscreen game or video.
#[allow(unsafe_code)] // Win32 window and display queries.
fn fills_display(window: HWND) -> Option<HMONITOR> {
	// SAFETY: Plain queries of a window handle that may already be gone.
	if unsafe { IsIconic(window) }.as_bool() {
		return None;
	}
	// SAFETY: As above.
	let monitor = unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONULL) };
	if monitor.is_invalid() {
		return None;
	}
	covers(window_rect(window)?, monitor_rect(monitor)?).then_some(monitor)
}

/// Whether `source` is a minimized window. Windows draws nothing for one (a game in
/// exclusive fullscreen minimizes when it loses focus), so capture gets no pictures until it
/// is restored.
#[allow(unsafe_code)] // Win32 window query.
/// A minimized window Leech cannot keep drawing (see [`Parker`]), so it shows nothing.
pub(crate) fn minimized(source: SourceId) -> bool {
	match source {
		SourceId::Window(id) => {
			let window = HWND(id as usize as *mut _);
			// SAFETY: A plain query of a window handle that may already be gone.
			unsafe { IsIconic(window) }.as_bool() && !parkable(window)
		}
		_ => false,
	}
}

/// Marks a window Leech parked, holding its own extended style (with a set top bit, so a
/// style of 0 still reads as present), for giving it back after Leech ended without doing so.
const PARKED_STYLE: PCWSTR = w!("LeechParkedStyle");
/// The window's own layered alpha plus one; absent when it was not layered.
const PARKED_ALPHA: PCWSTR = w!("LeechParkedAlpha");
/// The parking process's id and creation time: another Leech gives a window back only once
/// that process is gone, never while it still shows the window.
const PARKED_BY: PCWSTR = w!("LeechParkedBy");
const PARKED_SINCE: PCWSTR = w!("LeechParkedSince");
const PRESENT: usize = 1 << (usize::BITS - 2);

/// A process's creation time, which tells it from a later process given the same id.
#[allow(unsafe_code)] // Win32 process query.
fn created(process: HANDLE) -> usize {
	let [mut creation, mut exit, mut kernel, mut user] = [FILETIME::default(); 4];
	// SAFETY: Queries into owned locals.
	let _ = unsafe { GetProcessTimes(process, &mut creation, &mut exit, &mut kernel, &mut user) };
	((u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime)) as usize
}

/// Whether the Leech that parked a window (`PARKED_BY`, `PARKED_SINCE`) still runs.
#[allow(unsafe_code)] // Win32 process queries.
fn parker_running(window: HWND) -> bool {
	// SAFETY: Reads props of a window that may already be gone, and queries a process handle
	// this function owns and closes.
	unsafe {
		let id = GetPropW(window, PARKED_BY).0 as usize as u32;
		if id == 0 || id == GetCurrentProcessId() {
			return false;
		}
		let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, id) else {
			return false;
		};
		let mut code = 0;
		let running = GetExitCodeProcess(process, &mut code).is_ok()
			&& code == STILL_ACTIVE.0 as u32
			&& created(process) == GetPropW(window, PARKED_SINCE).0 as usize;
		let _ = CloseHandle(process);
		running
	}
}

/// What parking adds to a window's extended style: see-through and click-through, and not
/// activated by the system when the user minimizes or closes the active window, which would
/// otherwise pick it, the topmost window, next. An unowned window keeps its taskbar button,
/// which a no-activate window loses otherwise.
#[allow(unsafe_code)] // Win32 window query.
fn parked_look(window: HWND) -> isize {
	let look = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE;
	// SAFETY: A plain query of a window handle that may already be gone.
	let owned = unsafe { GetWindow(window, GW_OWNER) }.is_ok_and(|owner| !owner.is_invalid());
	(if owned { look } else { look | WS_EX_APPWINDOW }).0 as isize
}

/// A minimized window shown in a Stream to yourself window keeps drawing while parked:
/// restored without activation, see-through (alpha 1 of 255) and click-through, above other
/// windows, so apps that pause while minimized or covered (browsers, Spotify) keep painting
/// and capture keeps getting pictures. Activating it (taskbar, Alt+Tab) gives it back as it
/// was. Minimized again by anything else (Show desktop, the app, another program giving it
/// back) parks it again. Ending the capture minimizes it again. A window that fills a display
/// when restored (a game) is never parked: restoring an exclusive fullscreen game could
/// switch the display mode under whatever the user is doing.
pub(crate) struct Parker {
	window: HWND,
	parked: Option<Parked>,
}

struct Parked {
	style: isize,
	layered: Layered,
	placement: WINDOWPLACEMENT,
}

#[allow(unsafe_code)] // Win32 window state of another process's window.
impl Parker {
	pub(crate) fn new(source: SourceId) -> Option<Self> {
		match source {
			SourceId::Window(id) => Some(Self {
				window: HWND(id as usize as *mut _),
				parked: None,
			}),
			_ => None,
		}
	}

	/// Parks the window while it is minimized, and lets go once the user brings it up.
	pub(crate) fn tick(&mut self) {
		// SAFETY: Plain queries of a window handle that may already be gone.
		let (gone, foreground, minimized, style) = unsafe {
			(
				!IsWindow(Some(self.window)).as_bool(),
				GetForegroundWindow() == self.window,
				IsIconic(self.window).as_bool(),
				GetWindowLongPtrW(self.window, GWL_EXSTYLE),
			)
		};
		// Set at once by `park`; topmost arrives later, asynchronously, so it is not checked.
		let look = (WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE).0 as isize;
		if gone {
			self.parked = None;
		} else if foreground {
			// The user brought it up (taskbar, Alt+Tab). A minimized window can also stay the
			// active one; it waits, since parked it would be active yet unseen, and its taskbar
			// button would then minimize it instead of showing it.
			self.release(false);
		} else if self.parked.is_some() {
			// Minimized again, or its look undone, by anything but the user bringing it up:
			// Show desktop, the app itself, another program giving it back.
			if minimized || style & look != look {
				self.park(minimized);
			}
		} else if minimized && parkable(self.window) {
			self.park(true);
		}
	}

	/// Parks the window, or parks it again keeping what it was before it was first parked.
	/// Only a minimized window is shown again: showing a maximized one could restore it.
	fn park(&mut self, minimized: bool) {
		let window = self.window;
		if self.parked.is_none() {
			let mut placement = WINDOWPLACEMENT {
				length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
				..Default::default()
			};
			// SAFETY: Queries into owned locals.
			let style = unsafe { GetWindowLongPtrW(window, GWL_EXSTYLE) };
			// SAFETY: As above.
			if unsafe { GetWindowPlacement(window, &mut placement) }.is_err() {
				return;
			}
			let Ok(layered) = layered_attributes(window, style) else {
				return;
			};
			self.parked = Some(Parked {
				style,
				layered,
				placement,
			});
		}
		let Some(Parked { style, layered, .. }) = self.parked else {
			return;
		};
		// SAFETY: Style and position changes on a live window; the props let a later Leech
		// undo them. Async calls never wait on a window that stopped answering.
		unsafe {
			let _ = SetPropW(
				window,
				PARKED_STYLE,
				Some(HANDLE((style as usize | PRESENT) as *mut _)),
			);
			if let Some((_, alpha, _)) = layered {
				let _ = SetPropW(
					window,
					PARKED_ALPHA,
					Some(HANDLE((usize::from(alpha) + 1) as *mut _)),
				);
			}
			let _ = SetPropW(
				window,
				PARKED_BY,
				Some(HANDLE(GetCurrentProcessId() as usize as *mut _)),
			);
			let _ = SetPropW(
				window,
				PARKED_SINCE,
				Some(HANDLE(created(GetCurrentProcess()) as *mut _)),
			);
			SetWindowLongPtrW(window, GWL_EXSTYLE, style | parked_look(window));
			let _ = SetLayeredWindowAttributes(window, COLORREF(0), 1, LWA_ALPHA);
			let _ = SetWindowPos(
				window,
				Some(HWND_TOPMOST),
				0,
				0,
				0,
				0,
				SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
			);
			if minimized {
				let _ = ShowWindowAsync(window, SW_SHOWNOACTIVATE);
			}
		}
	}

	/// Gives the window its own look back: minimized again with its old placement when the
	/// capture ends, or as it is when the user brought it up.
	fn release(&mut self, minimize: bool) {
		let Some(parked) = self.parked.take() else {
			return;
		};
		let window = self.window;
		// SAFETY: Restores what `park` saved on a window that may already be gone.
		unsafe {
			if minimize {
				// Minimized while still invisible, with its old placement (maximized or not).
				let mut placement = parked.placement;
				placement.showCmd = SW_SHOWMINNOACTIVE.0 as u32;
				let _ = SetWindowPlacement(window, &placement);
			}
			restore_style(window, parked.style, parked.layered);
			if !minimize && parked.placement.flags.0 & WPF_RESTORETOMAXIMIZED.0 != 0 {
				// The user activated it; it was maximized before it was minimized.
				let _ = ShowWindowAsync(window, SW_MAXIMIZE);
			}
		}
	}
}

impl Drop for Parker {
	fn drop(&mut self) {
		self.release(true);
	}
}

/// Puts back a parked window's style, layered attributes and z-order, and drops the marks.
#[allow(unsafe_code)] // Win32 window state of another process's window.
fn restore_style(window: HWND, style: isize, layered: Layered) {
	// SAFETY: Style and position changes on a window that may already be gone.
	unsafe {
		SetWindowLongPtrW(window, GWL_EXSTYLE, style);
		if let Some((key, alpha, flags)) = layered {
			let _ = SetLayeredWindowAttributes(window, key, alpha, flags);
		}
		if style & WS_EX_TOPMOST.0 as isize == 0 {
			let _ = SetWindowPos(
				window,
				Some(HWND_NOTOPMOST),
				0,
				0,
				0,
				0,
				SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
			);
		}
		// A window that leaves the layered style repaints from scratch.
		let _ = RedrawWindow(
			Some(window),
			None,
			None,
			RDW_ERASE | RDW_INVALIDATE | RDW_FRAME | RDW_ALLCHILDREN,
		);
		for mark in [PARKED_STYLE, PARKED_ALPHA, PARKED_BY, PARKED_SINCE] {
			let _ = RemovePropW(window, mark);
		}
	}
}

/// Gives back windows this process parked, or a Leech that has ended (crashed, killed, or
/// ended before its capture threads did). Windows another running Leech parked stay parked:
/// it still shows them.
#[allow(unsafe_code)] // Win32 window enumeration.
pub(crate) fn recover_parked() {
	unsafe extern "system" fn each(window: HWND, _: LPARAM) -> BOOL {
		// SAFETY: Reads this window's props; restores it when Leech marked it.
		unsafe {
			let style = GetPropW(window, PARKED_STYLE).0 as usize;
			if style & PRESENT != 0 && !parker_running(window) {
				let alpha = GetPropW(window, PARKED_ALPHA).0 as usize;
				let _ = ShowWindowAsync(window, SW_SHOWMINNOACTIVE);
				restore_style(
					window,
					(style & !PRESENT) as isize,
					(alpha > 0).then(|| (COLORREF(0), (alpha - 1) as u8, LWA_ALPHA)),
				);
			}
		}
		true.into()
	}
	// SAFETY: The callback only touches the window it is given.
	let _ = unsafe { EnumWindows(Some(each), LPARAM(0)) };
}

type Layered = Option<(COLORREF, u8, LAYERED_WINDOW_ATTRIBUTES_FLAGS)>;

/// A layered window's own attributes, `Ok(None)` for a window that is not layered, and `Err`
/// for one drawing its own per-pixel alpha: it has no attributes, and changing its style
/// would break it, so it is never parked.
#[allow(unsafe_code)] // Win32 window query.
fn layered_attributes(window: HWND, style: isize) -> Result<Layered, ()> {
	if style & WS_EX_LAYERED.0 as isize == 0 {
		return Ok(None);
	}
	let (mut key, mut alpha, mut flags) = (COLORREF(0), 0_u8, LAYERED_WINDOW_ATTRIBUTES_FLAGS(0));
	// SAFETY: Queries into owned locals of a window that may already be gone.
	unsafe {
		GetLayeredWindowAttributes(window, Some(&mut key), Some(&mut alpha), Some(&mut flags))
	}
	.map(|()| Some((key, alpha, flags)))
	.map_err(|_| ())
}

/// Whether a minimized `window` can be parked to keep drawing.
#[allow(unsafe_code)] // Win32 window query.
fn parkable(window: HWND) -> bool {
	// SAFETY: A plain query of a window handle that may already be gone.
	let style = unsafe { GetWindowLongPtrW(window, GWL_EXSTYLE) };
	!fullscreen_when_restored(window) && layered_attributes(window, style).is_ok()
}

/// Whether `window` fills its display when restored: a game, which is never parked.
#[allow(unsafe_code)] // Win32 window and display queries.
fn fullscreen_when_restored(window: HWND) -> bool {
	let mut placement = WINDOWPLACEMENT {
		length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
		..Default::default()
	};
	// SAFETY: Queries into owned locals.
	if unsafe { GetWindowPlacement(window, &mut placement) }.is_err() {
		return false;
	}
	let normal = placement.rcNormalPosition;
	// SAFETY: As above.
	let monitor = unsafe { MonitorFromRect(&normal, MONITOR_DEFAULTTONEAREST) };
	monitor_rect(monitor).is_some_and(|display| {
		normal.right - normal.left >= display.right - display.left
			&& normal.bottom - normal.top >= display.bottom - display.top
	})
}

/// The display to duplicate instead of capturing: the one a fullscreen window fills while it
/// is the window on top there. A shared window that is minimized or covered never qualifies,
/// so duplication never shows anything the user did not choose to share.
fn fullscreen_display(source: SourceId) -> Option<isize> {
	match source {
		SourceId::Window(id) => {
			let window = HWND(id as usize as *mut _);
			let monitor = fills_display(window)?;
			(window_on_top(monitor_rect(monitor)?)? == window).then_some(monitor.0 as isize)
		}
		SourceId::Display(id) => {
			let monitor = HMONITOR(id as usize as *mut _);
			let window = window_on_top(monitor_rect(monitor)?)?;
			(!is_desktop(window) && fills_display(window) == Some(monitor))
				.then_some(monitor.0 as isize)
		}
		#[allow(unreachable_patterns)] // Portal may be absent from platform-scoped models.
		_ => None,
	}
}

/// How often the watcher looks for a fullscreen window.
const CHECK: Duration = Duration::from_millis(250);
/// After duplication fails, capture carries the share this long before a retry.
const RETRY: Duration = Duration::from_secs(10);

/// Owns the capture backends of one share and switches between them: window or display
/// capture normally, display duplication while a fullscreen game fills the shared display.
#[allow(unsafe_code)] // Win32 window and display queries.
fn watch(
	source: SourceId,
	flags: Flags,
	cursor: bool,
	mut capture: Option<CaptureControl<Handler, &'static str>>,
	halt: Arc<AtomicBool>,
) {
	let mut duplication: Option<Duplication> = None;
	let mut retry = Instant::now();
	let mut next_check = Instant::now();
	let window = match source {
		SourceId::Window(id) => Some(HWND(id as usize as *mut _)),
		_ => None,
	};
	while !halt.load(Ordering::Acquire) && !flags.stop.load(Ordering::Acquire) {
		let now = Instant::now();
		if now >= next_check {
			next_check = now + CHECK;
			// SAFETY: A plain validity query.
			if window.is_some_and(|window| !unsafe { IsWindow(Some(window)) }.as_bool()) {
				flags.stop.store(true, Ordering::Release);
				break;
			}
			let target = fullscreen_display(source);
			if let Some(monitor) = target
				&& duplication.as_ref().is_none_or(|d| d.monitor != monitor)
				&& now >= retry
			{
				match Duplication::open(monitor, flags.clone()) {
					Ok(opened) => {
						if let Some(control) = capture.take() {
							let _ = control.stop();
						}
						crate::stream_log::event(format_args!(
							"capture: a fullscreen window fills the display; duplicating it"
						));
						duplication = Some(opened);
					}
					Err(error) => {
						crate::stream_log::event(format_args!(
							"capture: display duplication unavailable ({error}); capture continues"
						));
						retry = now + RETRY;
					}
				}
			} else if target.is_none() && duplication.take().is_some() {
				crate::stream_log::event(format_args!("capture: fullscreen ended"));
			}
			if duplication.is_none() && capture.is_none() {
				match start_capture(source, flags.clone(), cursor) {
					Ok(control) => capture = Some(control),
					Err(error) => {
						crate::stream_log::event(format_args!("capture: {error}"));
						flags.stop.store(true, Ordering::Release);
						break;
					}
				}
			}
		}
		let wait = next_check.saturating_duration_since(Instant::now());
		let Some(active) = duplication.as_mut() else {
			std::thread::sleep(wait.min(Duration::from_millis(50)));
			continue;
		};
		match active.pump() {
			Ok(()) => std::thread::sleep(active.idle().min(wait)),
			// A display mode change, such as a game entering exclusive fullscreen, ends the
			// session; reopen it at once.
			Err(DuplicationError::AccessLost) => {
				let monitor = active.monitor;
				duplication = Duplication::open(monitor, flags.clone()).ok();
				if duplication.is_none() {
					retry = Instant::now() + Duration::from_secs(1);
					next_check = Instant::now();
				}
			}
			Err(error) => {
				crate::stream_log::event(format_args!(
					"capture: display duplication stopped ({error})"
				));
				duplication = None;
				retry = Instant::now() + RETRY;
				next_check = Instant::now();
			}
		}
	}
	drop(duplication);
	if let Some(control) = capture {
		let _ = control.stop();
	}
}

pub(crate) struct Capture {
	halt: Arc<AtomicBool>,
	watcher: Option<std::thread::JoinHandle<()>>,
	audio: Option<audio::Audio>,
	/// Why system audio is off although the share asked for it, until it is reported.
	audio_warning: Option<&'static str>,
}

impl Capture {
	#[allow(clippy::too_many_arguments)] // Media outputs of one explicitly started capture.
	pub(crate) fn start(
		settings: CaptureSettings,
		frames: SyncSender,
		audio: Option<tokio::sync::mpsc::Sender<AudioChunk>>,
		stop: Arc<AtomicBool>,
		ready: Arc<AtomicBool>,
		audio_epoch: Arc<AtomicU64>,
		pending: Arc<AtomicBool>,
		gpu: Arc<AtomicBool>,
		preview: Arc<Mutex<Option<image::RgbaImage>>>,
	) -> Result<Self, &'static str> {
		if settings.width == 0
			|| settings.height == 0
			|| settings.width > MAX_FRAME_WIDTH
			|| settings.height > MAX_FRAME_HEIGHT
			|| settings.fps == 0
		{
			return Err("Invalid screen capture settings");
		}
		let flags = Flags {
			frames,
			stop,
			pending,
			next_frame: Instant::now(),
			interval: Duration::from_secs_f64(1.0 / f64::from(settings.fps)),
			// Remote control: whoever steers waits on every picture.
			gap: (settings.fps > 60).then_some(Duration::from_millis(4)),
			gpu,
			preview,
			next_preview: Instant::now(),
			last_picture: Instant::now(),
			output: (settings.width, settings.height),
		};
		// Started here so a source that cannot be captured fails the share at once. A game
		// already covering its display goes straight to duplication, so window capture never
		// touches its presentation (or its cursor) even briefly.
		let first = match fullscreen_display(settings.source) {
			Some(_) => None,
			None => Some(start_capture(
				settings.source,
				flags.clone(),
				settings.cursor,
			)?),
		};
		let halt = Arc::new(AtomicBool::new(false));
		let watcher_halt = halt.clone();
		let (source, cursor) = (settings.source, settings.cursor);
		let watcher = std::thread::Builder::new()
			.name("screen-capture".into())
			.spawn(move || watch(source, flags, cursor, first, watcher_halt))
			.map_err(|_| "Screen capture could not be started")?;
		let mut capture = Self {
			halt,
			watcher: Some(watcher),
			audio: None,
			audio_warning: None,
		};
		if let Some(send) = audio {
			// The video goes on without system audio rather than failing the whole share.
			match audio::Audio::start(send, ready, audio_epoch) {
				Ok(audio) => capture.audio = Some(audio),
				// ponytail: leaks one short string per share whose audio failed to start.
				Err(error) => {
					crate::stream_log::event(format_args!("audio: could not start ({error})"));
					capture.audio_warning = Some(Box::leak(
						format!("Sharing without system audio: it could not start ({error})")
							.into_boxed_str(),
					))
				}
			}
		}
		Ok(capture)
	}

	/// Why system audio went off, once: it failed to start or its worker stopped.
	pub(crate) fn audio_lost(&mut self) -> Option<&'static str> {
		if self.audio.as_ref().is_some_and(audio::Audio::failed) {
			self.audio = None;
			crate::stream_log::event("audio: stopped");
			return Some("System audio stopped; sharing continues without it");
		}
		self.audio_warning.take()
	}
}

trait NativeSource:
	TryInto<windows_capture::settings::GraphicsCaptureItemType> + Send + 'static
{
	fn dimensions(&self) -> Option<(u32, u32)>;
}

impl NativeSource for Monitor {
	fn dimensions(&self) -> Option<(u32, u32)> {
		self.width().ok().zip(self.height().ok())
	}
}

impl NativeSource for Window {
	fn dimensions(&self) -> Option<(u32, u32)> {
		self.width()
			.ok()
			.and_then(|width| u32::try_from(width).ok())
			.zip(
				self.height()
					.ok()
					.and_then(|height| u32::try_from(height).ok()),
			)
	}
}

/// Window or display capture of `source`.
fn start_capture(
	source: SourceId,
	flags: Flags,
	cursor: bool,
) -> Result<CaptureControl<Handler, &'static str>, &'static str> {
	match source {
		SourceId::Display(id) => {
			let monitor = Monitor::enumerate()
				.map_err(|_| "Displays could not be enumerated")?
				.into_iter()
				.find(|monitor| monitor_id(monitor) == id)
				.ok_or("Selected display is no longer available")?;
			start_item(monitor, flags, cursor)
		}
		SourceId::Window(id) => {
			let window = Window::enumerate()
				.map_err(|_| "Windows could not be enumerated")?
				.into_iter()
				.find(|window| window_id(window) == id)
				.ok_or("Selected window is no longer available")?;
			// A game that fills the display is captured without the cursor even while covered:
			// capturing it can leave a fullscreen game without its own cursor.
			let cursor = cursor && fills_display(HWND(window.as_raw_hwnd())).is_none();
			start_item(window, flags, cursor)
		}
		#[allow(unreachable_patterns)] // Portal may be absent from platform-scoped models.
		_ => Err("The desktop screen picker is available only on Linux"),
	}
}

fn start_item<T>(
	item: T,
	flags: Flags,
	cursor: bool,
) -> Result<CaptureControl<Handler, &'static str>, &'static str>
where
	T: NativeSource,
{
	let Some((width, height)) = item.dimensions() else {
		return Err("Selected source dimensions are unavailable");
	};
	if !crate::screen::fits_capture(width, height) {
		return Err("Selected source has more pixels than the 4K capture limit");
	}
	let native = Settings::new(
		item,
		if cursor {
			CursorCaptureSettings::Default
		} else {
			CursorCaptureSettings::WithoutCursor
		},
		// Hide the border where supported; older Windows must keep the system default.
		if GraphicsCaptureApi::is_border_settings_supported().unwrap_or(false) {
			DrawBorderSettings::WithoutBorder
		} else {
			DrawBorderSettings::Default
		},
		SecondaryWindowSettings::Default,
		match flags.gap {
			Some(gap)
				if GraphicsCaptureApi::is_minimum_update_interval_supported().unwrap_or(false) =>
			{
				MinimumUpdateIntervalSettings::Custom(gap)
			}
			_ => MinimumUpdateIntervalSettings::Default,
		},
		DirtyRegionSettings::Default,
		ColorFormat::Bgra8,
		flags,
	);
	Handler::start_free_threaded(native).map_err(|_| "Screen capture could not be started")
}

impl Drop for Capture {
	fn drop(&mut self) {
		self.audio.take();
		self.halt.store(true, Ordering::Release);
		if let Some(watcher) = self.watcher.take() {
			let _ = watcher.join();
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
		RECT {
			left,
			top,
			right,
			bottom,
		}
	}

	#[test]
	fn only_a_window_covering_the_whole_display_is_fullscreen() {
		let display = rect(0, 0, 2560, 1440);
		assert!(covers(rect(0, 0, 2560, 1440), display));
		// Games often overshoot the display by their invisible frame.
		assert!(covers(rect(-8, -8, 2568, 1448), display));
		// A maximized window stops at the taskbar.
		assert!(!covers(rect(0, 0, 2560, 1392), display));
		assert!(!covers(rect(2560, 0, 5120, 1440), display));
		assert!(!covers(display, rect(0, 0, 0, 0)));
	}

	/// Live check on this machine's primary display: duplication delivers GPU pictures through
	/// the same converter as window capture, and the encoder reading them on another thread,
	/// as in a share, is not held up by the duplication. Reads the screen into memory only;
	/// a changing screen (a playing video) gives the most pictures.
	#[test]
	#[ignore = "needs a desktop session and a GPU"]
	fn duplication_delivers_converted_pictures() {
		let (frames, received) = crate::screen::latest::channel();
		let pending = Arc::new(AtomicBool::new(false));
		let stop = Arc::new(AtomicBool::new(false));
		let flags = Flags {
			frames,
			stop: stop.clone(),
			pending: pending.clone(),
			next_frame: Instant::now(),
			interval: Duration::from_millis(16),
			gap: None,
			gpu: Arc::new(AtomicBool::new(true)),
			preview: Arc::new(Mutex::new(None)),
			next_preview: Instant::now(),
			last_picture: Instant::now(),
			output: (1280, 720),
		};
		let monitor = Monitor::primary()
			.expect("primary display")
			.as_raw_hmonitor() as isize;
		let halt = stop.clone();
		let capture = std::thread::spawn(move || {
			let _resolution = crate::timer::Resolution::acquire();
			let mut duplication = Duplication::open(monitor, flags).expect("duplication");
			while !halt.load(Ordering::Acquire) {
				duplication.pump().expect("duplicated picture");
				std::thread::sleep(duplication.idle());
			}
		});
		let _resolution = crate::timer::Resolution::acquire();
		let deadline = Instant::now() + Duration::from_secs(5);
		let (mut pictures, mut encoder, mut bytes, mut times) = (0, None, 0, Vec::new());
		while Instant::now() < deadline && pictures < 60 {
			if let Ok(frame) = received.recv_timeout(Duration::from_millis(100)) {
				let surface = frame.surface.expect("GPU picture");
				assert_eq!((frame.width, frame.height), (1280, 720));
				// The hardware encoder reads pictures of the duplication's own device.
				let encoder = encoder.get_or_insert_with(|| {
					crate::video_encode::hardware::Encoder::with_device(
						crate::video_encode::Config {
							width: 1280,
							height: 720,
							fps: 60,
							bit_rate: 4_000_000,
							max_bytes: 4 << 20,
							keyframe_interval: 3000,
							profile: crate::video_encode::Profile::Main,
						},
						&surface.device,
					)
					.expect("hardware encoder on the duplication device")
				});
				pending.store(false, Ordering::Release);
				let started = Instant::now();
				bytes += encoder
					.encode_surface(&surface, pictures == 0)
					.expect("encode")
					.0
					.len();
				if pictures > 0 {
					times.push(started.elapsed());
				}
				pictures += 1;
			}
		}
		stop.store(true, Ordering::Release);
		capture.join().expect("capture thread");
		assert!(pictures > 0, "no duplicated pictures in 5 s");
		assert!(bytes > 0, "the encoder produced nothing");
		times.sort();
		eprintln!("{pictures} pictures, encode times {times:?}");
		if let Some(median) = times.get(times.len() / 2) {
			assert!(
				*median < Duration::from_millis(30),
				"encoding waits for the duplication: median {median:?}"
			);
		}
	}
}

#[cfg(test)]
#[allow(unsafe_code)]
mod parking {
	use super::*;
	use windows::Win32::UI::WindowsAndMessaging::{
		CreateWindowExW, DestroyWindow, ES_MULTILINE, WINDOW_EX_STYLE, WINDOW_STYLE,
		WS_OVERLAPPEDWINDOW,
	};

	fn settle() {
		// Async window calls land on this thread's window when it pumps messages.
		use windows::Win32::UI::WindowsAndMessaging::{
			DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
		};
		for _ in 0..10 {
			let mut message = MSG::default();
			// SAFETY: A message pump for the test's own window.
			unsafe {
				while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
					let _ = TranslateMessage(&message);
					DispatchMessageW(&message);
				}
			}
			std::thread::sleep(Duration::from_millis(20));
		}
	}

	#[test]
	#[ignore = "creates a minimized window; run by hand on Windows"]
	fn a_minimized_window_parks_invisibly_and_goes_back_minimized_as_it_was() {
		// SAFETY: A window this test owns.
		let window = unsafe {
			CreateWindowExW(
				WINDOW_EX_STYLE(0),
				w!("EDIT"),
				w!("Leech parking test"),
				WS_OVERLAPPEDWINDOW | WINDOW_STYLE(ES_MULTILINE as u32),
				200,
				200,
				480,
				270,
				None,
				None,
				None,
				None,
			)
		}
		.unwrap();
		// SAFETY: As above.
		let _ = unsafe { ShowWindowAsync(window, SW_SHOWMINNOACTIVE) };
		settle();
		let style = unsafe { GetWindowLongPtrW(window, GWL_EXSTYLE) };
		let mut parker = Parker::new(SourceId::Window(window.0 as usize as u64)).unwrap();
		parker.tick();
		settle();
		// SAFETY: Queries of the test's window.
		unsafe {
			assert!(!IsIconic(window).as_bool(), "parked windows are restored");
			let parked = GetWindowLongPtrW(window, GWL_EXSTYLE);
			assert_ne!(
				parked & WS_EX_TRANSPARENT.0 as isize,
				0,
				"and click-through"
			);
			// Never picked when the user minimizes or closes the active window, yet still on the
			// taskbar (an unowned window).
			let kept = (WS_EX_NOACTIVATE | WS_EX_APPWINDOW).0 as isize;
			assert_eq!(parked & kept, kept, "not activated by the system");
			assert_ne!(GetPropW(window, PARKED_STYLE).0 as usize & PRESENT, 0);
			// Minimized again by something else (Show desktop, another program giving it back):
			// the next look parks it again, still keeping the style it had before.
			let _ = ShowWindowAsync(window, SW_SHOWMINNOACTIVE);
		}
		restore_style(window, style, None);
		settle();
		parker.tick();
		settle();
		// SAFETY: As above.
		unsafe {
			assert!(!IsIconic(window).as_bool(), "minimized again, parked again");
			assert_ne!(GetWindowLongPtrW(window, GWL_EXSTYLE), style);
			assert_eq!(
				GetPropW(window, PARKED_STYLE).0 as usize & !PRESENT,
				style as usize
			);
		}
		// Its look undone while it stays restored: the next look parks it again too.
		restore_style(window, style, None);
		parker.tick();
		settle();
		// SAFETY: As above.
		unsafe {
			let parked = GetWindowLongPtrW(window, GWL_EXSTYLE);
			assert_ne!(
				parked & WS_EX_TRANSPARENT.0 as isize,
				0,
				"look undone, parked again"
			);
			assert_ne!(GetPropW(window, PARKED_STYLE).0 as usize & PRESENT, 0);
		}
		drop(parker);
		settle();
		// SAFETY: As above.
		unsafe {
			assert!(
				IsIconic(window).as_bool(),
				"ending the view minimizes it again"
			);
			assert_eq!(GetWindowLongPtrW(window, GWL_EXSTYLE), style);
			assert!(GetPropW(window, PARKED_STYLE).is_invalid());
		}
		// A Leech that ended while parked: the marks alone give the window back.
		let mut parker = Parker::new(SourceId::Window(window.0 as usize as u64)).unwrap();
		parker.tick();
		settle();
		std::mem::forget(parker);
		recover_parked();
		settle();
		// SAFETY: As above.
		unsafe {
			assert!(
				IsIconic(window).as_bool(),
				"recovered windows are minimized"
			);
			assert_eq!(GetWindowLongPtrW(window, GWL_EXSTYLE), style);
			assert!(GetPropW(window, PARKED_STYLE).is_invalid());
		}
		// Parked by another Leech that still runs (here a waiting shell): a Leech starting or
		// ending leaves it parked, and gives it back once that process is gone.
		let mut parker = Parker::new(SourceId::Window(window.0 as usize as u64)).unwrap();
		parker.tick();
		settle();
		std::mem::forget(parker);
		let mut other = std::process::Command::new("cmd")
			.stdin(std::process::Stdio::piped())
			.stdout(std::process::Stdio::null())
			.spawn()
			.unwrap();
		// SAFETY: Marks on the test's window, from a process handle closed right after.
		unsafe {
			let process =
				OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, other.id()).unwrap();
			let _ = SetPropW(
				window,
				PARKED_BY,
				Some(HANDLE(other.id() as usize as *mut _)),
			);
			let _ = SetPropW(
				window,
				PARKED_SINCE,
				Some(HANDLE(created(process) as *mut _)),
			);
			let _ = CloseHandle(process);
		}
		recover_parked();
		settle();
		// SAFETY: As above.
		unsafe {
			assert!(!IsIconic(window).as_bool(), "another Leech's window stays");
			assert_ne!(GetPropW(window, PARKED_STYLE).0 as usize & PRESENT, 0);
		}
		other.kill().unwrap();
		other.wait().unwrap();
		recover_parked();
		settle();
		// SAFETY: As above.
		unsafe {
			assert!(IsIconic(window).as_bool(), "and comes back once it ended");
			assert_eq!(GetWindowLongPtrW(window, GWL_EXSTYLE), style);
			assert!(GetPropW(window, PARKED_BY).is_invalid());
			let _ = DestroyWindow(window);
		}
	}
}
