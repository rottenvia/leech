//! How long a change on the controlled screen takes to arrive as a decoded picture, measured
//! over loopback on this PC. Opens a small window that blinks without taking focus, so it runs
//! only on request:
//! `cargo test --release -p discord-voice picture_latency_on_this_pc -- --ignored --nocapture`.
#![allow(unsafe_code)]
use super::{Host, HostConfig, Permission, Viewer, tests::pair};
use std::sync::{
	Arc,
	atomic::{AtomicBool, Ordering},
	mpsc,
};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{COLORREF, HWND, RECT};
use windows::Win32::Graphics::Gdi::{
	CreateSolidBrush, DeleteObject, FillRect, GdiFlush, GetDC, ReleaseDC,
};
use windows::Win32::System::Threading::{
	GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL,
};
use windows::Win32::UI::WindowsAndMessaging::{
	CreateWindowExW, DestroyWindow, SW_SHOWNOACTIVATE, ShowWindow, WS_EX_NOACTIVATE,
	WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::w;

/// Where the blinking square sits on the screen, and its size.
const AT: (i32, i32) = (24, 24);
const SIZE: i32 = 120;

fn blinker(x: i32) -> HWND {
	// SAFETY: a window the calling thread owns.
	unsafe {
		let window = CreateWindowExW(
			WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT,
			w!("STATIC"),
			w!("Leech latency test"),
			WS_POPUP,
			x,
			AT.1,
			SIZE,
			SIZE,
			None,
			None,
			None,
			None,
		)
		.unwrap();
		let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
		window
	}
}

fn fill(window: HWND, bright: bool) {
	let shade = if bright { 0x00FF_FFFF } else { 0 };
	// SAFETY: the test's own window; every object made here is released here.
	unsafe {
		let context = GetDC(Some(window));
		let brush = CreateSolidBrush(COLORREF(shade));
		let area = RECT {
			left: 0,
			top: 0,
			right: SIZE,
			bottom: SIZE,
		};
		FillRect(context, &area, brush);
		let _ = DeleteObject(brush.into());
		let _ = GdiFlush();
		ReleaseDC(Some(window), context);
	}
}

#[test]
#[ignore = "blinks a small window on the primary display; run by hand on Windows"]
fn picture_latency_on_this_pc() {
	// On a busy PC the clock must not wait for a processor itself.
	// SAFETY: plain values; the pseudo handle needs no closing.
	let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) };
	for moving in [false, true] {
		measure(moving);
	}
}

/// `moving` keeps the screen changing next to the square, as a game does.
fn measure(moving: bool) {
	let runtime = tokio::runtime::Builder::new_multi_thread()
		.worker_threads(2)
		.enable_all()
		.build()
		.unwrap();
	let window = blinker(AT.0);
	let done = Arc::new(AtomicBool::new(false));
	let stop = done.clone();
	let mover = std::thread::spawn(move || {
		let other = blinker(AT.0 + 2 * SIZE);
		let mut bright = false;
		while !stop.load(Ordering::Acquire) {
			if moving {
				bright = !bright;
				fill(other, bright);
			}
			std::thread::sleep(Duration::from_millis(3));
		}
		// SAFETY: the window made above.
		let _ = unsafe { DestroyWindow(other) };
	});
	fill(window, false);
	let (host_link, viewer_link) = runtime.block_on(pair(93));
	let handle = runtime.handle();
	let (woken, pictures) = mpsc::sync_channel(64);
	let viewer = Viewer::start(viewer_link, handle, move || {
		let _ = woken.try_send(());
	})
	.unwrap();
	let host = Host::start(
		host_link,
		HostConfig {
			permission: Some(Permission::Keyboard),
			paused: true,
			audio: false,
			dpi: Some(800),
		},
		handle,
		|| {},
	)
	.unwrap();
	// Warm up: the first pictures open the encoder and the decoder, and the viewer finds out
	// whether it keeps up with 120 a second.
	let started = Instant::now();
	let mut bright = false;
	while started.elapsed() < Duration::from_secs(4) {
		bright = !bright;
		fill(window, bright);
		std::thread::sleep(Duration::from_millis(30));
	}
	fill(window, false);
	std::thread::sleep(Duration::from_millis(300));
	while pictures.try_recv().is_ok() {}
	let _ = viewer.take_picture();
	let mut waits = Vec::new();
	let mut missed = 0;
	bright = false;
	for round in 0..160u64 {
		bright = !bright;
		let changed = Instant::now();
		fill(window, bright);
		let deadline = changed + Duration::from_millis(500);
		let seen = loop {
			let Some(left) = deadline.checked_duration_since(Instant::now()) else {
				break None;
			};
			if pictures.recv_timeout(left).is_err() {
				break None;
			}
			let Some(picture) = viewer.take_picture() else {
				continue;
			};
			let status = viewer.status();
			let [x, y, width, height] = status.content;
			let across = |at: i32, size: u32, start: f32, part: f32, full: u32| {
				let middle = (at + SIZE / 2) as f32 / size.max(1) as f32;
				((start + middle * part) * full as f32) as usize
			};
			let column = across(AT.0, status.screen.0, x, width, picture.width);
			let row = across(AT.1, status.screen.1, y, height, picture.height);
			let luma = picture.data[row * picture.width as usize + column];
			if (luma > 128) == bright {
				break Some(changed.elapsed());
			}
		};
		match seen {
			Some(wait) => waits.push(wait.as_secs_f64() * 1000.0),
			None => missed += 1,
		}
		// Irregular, so changes land anywhere between two pictures.
		std::thread::sleep(Duration::from_micros(40_000 + (round * 7919) % 33_000));
	}
	assert_eq!(viewer.status().dpi, Some(800));
	assert!(!host.status().away);
	viewer.set_away(true);
	std::thread::sleep(Duration::from_millis(60));
	assert!(host.status().away);
	host.end();
	done.store(true, Ordering::Release);
	let _ = mover.join();
	// SAFETY: the window made above.
	let _ = unsafe { DestroyWindow(window) };
	waits.sort_by(f64::total_cmp);
	let at = |share: f64| waits[((waits.len() - 1) as f64 * share) as usize];
	println!(
		"screen to decoded picture, {}: {} changes, {missed} missed, mean {:.1} ms, median {:.1}, p90 {:.1}, worst {:.1}",
		if moving { "moving" } else { "still" },
		waits.len(),
		waits.iter().sum::<f64>() / waits.len() as f64,
		at(0.5),
		at(0.9),
		at(1.0)
	);
	assert!(missed < 5, "{missed} changes never arrived");
}

/// How evenly the host's own pointer moves on the viewer's screen while pictures go out beside
/// it. The pointer is a made up one: the real one is never touched.
#[test]
#[ignore = "captures the primary display; run by hand on Windows"]
fn their_pointer_is_smooth_on_this_pc() {
	const WIDTH: i32 = 1000;
	// SAFETY: plain values; the pseudo handle needs no closing.
	let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) };
	let runtime = tokio::runtime::Builder::new_multi_thread()
		.worker_threads(2)
		.enable_all()
		.build()
		.unwrap();
	let done = Arc::new(AtomicBool::new(false));
	let stop = done.clone();
	let start = Instant::now();
	let hand = std::thread::spawn(move || {
		// SAFETY: as above.
		let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) };
		let window = blinker(AT.0);
		let mut bright = false;
		while !stop.load(Ordering::Acquire) {
			// A pixel a millisecond, so where it is says when it was there.
			let at = start.elapsed().as_millis() as i32 % WIDTH;
			*super::host::TEST_PLACE.lock().unwrap() = Some((at, 100));
			bright = !bright;
			fill(window, bright);
			std::thread::sleep(Duration::from_millis(1));
		}
		*super::host::TEST_PLACE.lock().unwrap() = None;
		// SAFETY: the window made above.
		let _ = unsafe { DestroyWindow(window) };
	});
	let (host_link, viewer_link) = runtime.block_on(pair(94));
	let (woken, wakes) = mpsc::sync_channel(256);
	let viewer = Viewer::start(viewer_link, runtime.handle(), move || {
		let _ = woken.try_send(());
	})
	.unwrap();
	let host = Host::start(
		host_link,
		HostConfig {
			permission: Some(Permission::Keyboard),
			paused: true,
			audio: false,
			dpi: None,
		},
		runtime.handle(),
		|| {},
	)
	.unwrap();
	let (warm, end) = (Duration::from_secs(4), Duration::from_secs(16));
	let begun = Instant::now();
	let (mut last, mut before) = (None, None);
	let (mut gaps, mut lags, mut pictures) = (Vec::new(), Vec::new(), 0);
	while begun.elapsed() < end {
		let _ = wakes.recv_timeout(Duration::from_millis(100));
		let now = Instant::now();
		let measuring = begun.elapsed() > warm;
		pictures += u32::from(viewer.take_picture().is_some() && measuring);
		let status = viewer.status();
		if status.their_pointer == last || status.screen.0 == 0 {
			continue;
		}
		last = status.their_pointer;
		if let (Some((x, _)), true) = (last, measuring) {
			let was = (x * status.screen.0 as f32) as i32;
			let is = now.duration_since(start).as_millis() as i32 % WIDTH;
			// Its pixel may round to the next one, which is nobody's delay.
			lags.push(f64::from(
				(is - was + WIDTH / 2).rem_euclid(WIDTH) - WIDTH / 2,
			));
			if let Some(before) = before {
				gaps.push(now.duration_since(before).as_secs_f64() * 1000.0);
			}
		}
		before = Some(now);
	}
	host.end();
	done.store(true, Ordering::Release);
	let _ = hand.join();
	let seconds = (end - warm).as_secs_f64();
	let line = |what: &str, values: &mut Vec<f64>| {
		values.sort_by(f64::total_cmp);
		let at = |share: f64| values[((values.len() - 1) as f64 * share) as usize];
		println!(
			"{what}: median {:.1} ms, p95 {:.1}, p99 {:.1}, worst {:.1}",
			at(0.5),
			at(0.95),
			at(0.99),
			at(1.0)
		);
		at(0.95)
	};
	println!(
		"their pointer moved {:.0} times a second beside {:.0} pictures",
		gaps.len() as f64 / seconds,
		f64::from(pictures) / seconds
	);
	let gap = line("between two moves", &mut gaps);
	line("behind the hand", &mut lags);
	assert!(gap < 25.0, "it stutters");
}
