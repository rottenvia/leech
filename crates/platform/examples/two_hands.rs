//! Two hands on one mouse, for real: draws with this PC's own mouse and as a controller at the
//! same time, in whatever is on the screen there. For a look at a drawing program after a change
//! to `remote_input` or `peer_cursor`. It moves the real mouse, so it waits until nobody used
//! this PC for a while.
//!
//! `cargo run -p platform --example two_hands -- LEFT TOP WIDTH HEIGHT IDLE_SECONDS WAYS_FILE`
//!
//! The upper half gets the controller's strokes, the lower one this PC's own. The file gets every
//! stroke as it should look: `c` or `h`, then x,y points.
#![allow(unsafe_code)]

#[cfg(not(target_os = "windows"))]
fn main() {}

#[cfg(target_os = "windows")]
fn main() {
	windows_only::main();
}

#[cfg(target_os = "windows")]
mod windows_only {
	use platform::peer_cursor::{PeerCursor, own_place, own_presses};
	use platform::remote_input::{Injector, Input, MouseButton, ScreenRect};
	use std::fmt::Write as _;
	use std::time::{Duration, Instant};
	use windows::Win32::System::SystemInformation::GetTickCount;
	use windows::Win32::UI::Input::KeyboardAndMouse::{
		GetLastInputInfo, INPUT, INPUT_0, INPUT_MOUSE, LASTINPUTINFO, MOUSE_EVENT_FLAGS,
		MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput,
	};
	use windows::Win32::UI::WindowsAndMessaging::{
		GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN, SetCursorPos, SetProcessDPIAware,
	};

	/// A stroke: when it begins, how long it takes, its points.
	type Stroke = (f32, f32, Vec<(i32, i32)>);

	fn screen() -> (i32, i32) {
		// SAFETY: reads system values.
		unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) }
	}

	/// This PC's own mouse, without Leech's marks: motion towards `to`, as a mouse sends it.
	/// Windows makes its own of the speed, so this goes on from wherever the pointer got to.
	fn hand(flags: MOUSE_EVENT_FLAGS, to: (i32, i32)) {
		let now = own_place().unwrap_or(to);
		let step = |to: i32, now: i32| ((to - now) as f32 * 0.7).round().clamp(-40.0, 40.0) as i32;
		let input = INPUT {
			r#type: INPUT_MOUSE,
			Anonymous: INPUT_0 {
				mi: MOUSEINPUT {
					dx: step(to.0, now.0),
					dy: step(to.1, now.1),
					dwFlags: flags | MOUSEEVENTF_MOVE,
					..Default::default()
				},
			},
		};
		// SAFETY: one initialized mouse INPUT with its size.
		unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
	}

	fn idle() -> Duration {
		let mut last = LASTINPUTINFO {
			cbSize: size_of::<LASTINPUTINFO>() as u32,
			dwTime: 0,
		};
		// SAFETY: a stack struct with its size set.
		unsafe {
			let _ = GetLastInputInfo(&mut last);
			Duration::from_millis(u64::from(GetTickCount().wrapping_sub(last.dwTime)))
		}
	}

	/// Where on `strokes` a hand is after `time`, and whether it is down.
	fn place(strokes: &[Stroke], time: f32) -> ((i32, i32), bool) {
		let mut at = strokes[0].2[0];
		for (begin, takes, points) in strokes {
			if time < *begin {
				return (points[0], false);
			}
			let share = (time - begin) / takes;
			if share < 1.0 {
				return (points[(share * points.len() as f32) as usize], true);
			}
			at = points[points.len() - 1];
		}
		(at, false)
	}

	pub fn main() {
		// SAFETY: before any window.
		let _ = unsafe { SetProcessDPIAware() };
		let args: Vec<String> = std::env::args().skip(1).collect();
		let number = |index: usize| args[index].parse::<i32>().expect("a number");
		let (left, top, width, height) = (number(0), number(1), number(2), number(3));
		let (quiet, file) = (Duration::from_secs(number(4) as u64), &args[5]);
		let half = height / 2;
		let circles = |x: i32, turns: f32| -> Vec<(i32, i32)> {
			let radius = half as f32 * 0.35;
			(0..=200)
				.map(|step| {
					let turn = step as f32 / 200.0 * turns * std::f32::consts::TAU;
					let radius = radius * (1.0 - step as f32 / 400.0);
					(
						left + x + (radius * turn.cos()) as i32,
						top + half / 2 + (radius * turn.sin()) as i32,
					)
				})
				.collect()
		};
		let zigzag = |x: i32, wide: i32, tips: f32| -> Vec<(i32, i32)> {
			(0..=200)
				.map(|step| {
					let share = step as f32 / 200.0;
					let up = 1.0 - ((share * tips).fract() * 2.0 - 1.0).abs();
					(
						left + x + (wide as f32 * share) as i32,
						top + half - 30 - (up * (half - 60) as f32) as i32,
					)
				})
				.collect()
		};
		let wave = |x: i32, wide: i32, tops: f32| -> Vec<(i32, i32)> {
			(0..=200)
				.map(|step| {
					let share = step as f32 / 200.0;
					let up = (share * tops * std::f32::consts::TAU).cos() / 2.0;
					(
						left + x + (wide as f32 * share) as i32,
						top + half + half / 2 + (up * (half - 60) as f32) as i32,
					)
				})
				.collect()
		};
		let part = width / 6;
		// The host's first, theirs inside it; then theirs first, cut by three of the host's.
		let host = [
			(0.3, 1.6, wave(20, part * 2, 3.0)),
			(3.6, 0.4, wave(part * 2 + 60, part, 1.0)),
			(4.2, 0.4, wave(part * 3 + 80, part, 1.0)),
			(4.8, 0.4, wave(part * 4 + 100, part, 1.0)),
		];
		let controller = [
			(0.6, 1.0, circles(part, 2.0)),
			(3.0, 2.2, circles(part * 3, 3.0)),
			(5.3, 0.3, zigzag(part * 4 + 50, part + 50, 4.0)),
		];
		while idle() < quiet {
			std::thread::sleep(Duration::from_millis(500));
		}

		let (wide, tall) = screen();
		let mut injector = Injector::new(ScreenRect {
			x: 0,
			y: 0,
			width: wide,
			height: tall,
		});
		let first = host[0].2[0];
		// SAFETY: plain values.
		let _ = unsafe { SetCursorPos(first.0, first.1) };
		let mut peer = PeerCursor::start();
		let begin = Instant::now();
		// Gives back where its strokes went and the longest Windows took to take a motion.
		let own = std::thread::spawn(move || {
			let mut strokes: Vec<Vec<(i32, i32)>> = Vec::new();
			let mut was = false;
			let mut longest = Duration::ZERO;
			// The furthest its pointer went in one step: it is moved by 40 at most.
			let (mut hop, mut before_at) = (0, own_place());
			while begin.elapsed().as_secs_f32() < 5.4 {
				let (at, down) = place(&host, begin.elapsed().as_secs_f32());
				let before = Instant::now();
				if was == down {
					hand(MOUSE_EVENT_FLAGS(0), at);
				} else {
					let flags = if down {
						strokes.push(Vec::new());
						MOUSEEVENTF_LEFTDOWN
					} else {
						MOUSEEVENTF_LEFTUP
					};
					hand(flags, own_place().unwrap_or(at));
				}
				longest = longest.max(before.elapsed());
				was = down;
				let now_at = own_place();
				if let (Some(a), Some(b)) = (before_at, now_at) {
					hop = hop.max((a.0 - b.0).abs().max((a.1 - b.1).abs()));
				}
				before_at = now_at;
				if let (true, Some(stroke), Some(place)) = (down, strokes.last_mut(), own_place()) {
					stroke.push(place);
				}
				std::thread::sleep(Duration::from_millis(1));
			}
			(strokes, longest, hop)
		});
		let mut was = false;
		let mut last = None;
		// Where the controller really was: a quick hand is seen only every few pixels.
		let mut asked: Vec<Vec<(i32, i32)>> = Vec::new();
		let mut longest = Duration::ZERO;
		while begin.elapsed().as_secs_f32() < 6.0 || injector.restoring() {
			let (at, down) = place(&controller, begin.elapsed().as_secs_f32());
			let before = Instant::now();
			let button = MouseButton::Left;
			if was && !down {
				injector.apply(Input::Button { button, down }, true, true);
			}
			if last.replace(at) != Some(at) {
				injector.apply(
					Input::Move {
						x: (at.0 as f32 + 0.5) / wide as f32,
						y: (at.1 as f32 + 0.5) / tall as f32,
						dx: 1,
						dy: 1,
					},
					true,
					true,
				);
			}
			if down && !was {
				injector.apply(Input::Button { button, down }, true, true);
				asked.push(Vec::new());
			}
			if let (true, Some(stroke)) = (down, asked.last_mut()) {
				stroke.push(at);
			}
			was = down;
			injector.settle();
			if let Some(peer) = &mut peer {
				peer.place(injector.peer());
			}
			longest = longest.max(before.elapsed());
			std::thread::sleep(Duration::from_millis(4));
			assert!(
				begin.elapsed() < Duration::from_secs(20),
				"something still waits"
			);
		}
		let (host, slowest, hop) = own.join().expect("this PC's own hand");
		injector.release_all();
		println!(
			"done after {:.1} s; waited, forgotten: {:?}; own presses, cursor taken back: {:?}; \
			longest step of the controller {longest:?}, of this PC's own mouse {slowest:?}; \
			its pointer went {hop} px at once",
			begin.elapsed().as_secs_f32(),
			injector.take_waited(),
			own_presses()
		);
		let controller = asked.iter().map(|points| ("c", points));
		let mut ways = String::new();
		for (name, points) in controller.chain(host.iter().map(|points| ("h", points))) {
			let _ = write!(ways, "{name}");
			for (x, y) in points {
				let _ = write!(ways, " {x},{y}");
			}
			ways.push('\n');
		}
		std::fs::write(file, ways).expect("the file is written");
	}
}
