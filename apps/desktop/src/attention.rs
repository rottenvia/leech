//! Watches whether the stream this device's user watches is really on their screen, and tells
//! the call, whose audio carries it to the streamer. It runs beside the interface, which stands
//! still while Leech is minimized or behind a game.
use discord_voice::Controls;
use std::{
	sync::{
		Arc, Mutex, PoisonError,
		atomic::{AtomicBool, Ordering},
	},
	time::{Duration, Instant},
};
use tokio::sync::watch;

/// How often it looks. With the call's next packet and the way there, the streamer sees an
/// Alt+Tab well within 200 ms.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const EVERY: Duration = Duration::from_millis(60);
/// The picture takes a moment to come up at first, and to move into its own window or back:
/// nobody looks away then.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const SETTLE: Duration = Duration::from_millis(700);

/// Where the interface last put the stream.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct Place {
	/// The main window, and the part of it the picture fills in physical pixels.
	pub main: Option<(isize, [i32; 4])>,
	/// The title of the picture-in-picture window.
	pub popped_out: Option<String>,
}

/// Looks for as long as it lives.
pub struct Attention {
	place: Arc<Mutex<Option<Place>>>,
	stop: Arc<AtomicBool>,
}

impl Attention {
	/// `None` where the system cannot tell; the streamer then always sees a normal face.
	#[cfg(target_os = "windows")]
	pub fn start(controls: watch::Sender<Controls>) -> Option<Self> {
		let place = Arc::new(Mutex::new(None::<Place>));
		let stop = Arc::new(AtomicBool::new(false));
		let (looking, stopped) = (place.clone(), stop.clone());
		std::thread::Builder::new()
			.name("stream-attention".into())
			.spawn(move || {
				let (mut window, mut popped_out, mut since) = (None, None, Instant::now());
				while !stopped.load(Ordering::Acquire) {
					let place = looking
						.lock()
						.unwrap_or_else(PoisonError::into_inner)
						.clone();
					// Nothing is said before the interface drew its first frame of it.
					if let Some(place) = place {
						// The first one counts as a move, too.
						if popped_out.as_ref() != Some(&place.popped_out) {
							(popped_out, since) = (Some(place.popped_out.clone()), Instant::now());
						}
						let sees = on_screen(&place, &mut window) || since.elapsed() < SETTLE;
						tell(&controls, Some(!sees));
					}
					std::thread::sleep(EVERY);
				}
				tell(&controls, None);
			})
			.ok()?;
		Some(Self { place, stop })
	}
	#[cfg(not(target_os = "windows"))]
	pub fn start(_controls: watch::Sender<Controls>) -> Option<Self> {
		None
	}

	pub fn place(&self, place: Place) {
		let mut held = self.place.lock().unwrap_or_else(PoisonError::into_inner);
		if held.as_ref() != Some(&place) {
			*held = Some(place);
		}
	}
}

impl Drop for Attention {
	fn drop(&mut self) {
		self.stop.store(true, Ordering::Release);
	}
}

#[cfg(target_os = "windows")]
fn tell(controls: &watch::Sender<Controls>, away: Option<bool>) {
	controls.send_if_modified(|controls| std::mem::replace(&mut controls.away, away) != away);
}

/// `window` keeps the picture-in-picture window between looks: finding it takes a walk through
/// every window there is.
#[cfg(target_os = "windows")]
fn on_screen(place: &Place, window: &mut Option<(String, isize)>) -> bool {
	use platform::visibility::{Shown, seen, window as find};
	if let Some((main, part)) = place.main
		&& seen(Shown {
			window: main,
			part: Some(part),
		}) {
		return true;
	}
	let Some(title) = &place.popped_out else {
		*window = None;
		return false;
	};
	let look = |window: isize| seen(Shown { window, part: None });
	if window
		.as_ref()
		.is_some_and(|(held, window)| held == title && look(*window))
	{
		return true;
	}
	*window = find(title).map(|window| (title.clone(), window));
	window.as_ref().is_some_and(|(_, window)| look(*window))
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
	use super::*;

	#[test]
	fn a_stream_nobody_draws_is_away_until_watching_ends() {
		let (controls, heard) = watch::channel(Controls::default());
		let attention = Attention::start(controls).unwrap();
		let wait = |state: Option<bool>| {
			let until = std::time::Instant::now() + Duration::from_secs(5);
			while heard.borrow().away != state {
				assert!(
					std::time::Instant::now() < until,
					"still {:?}",
					heard.borrow().away
				);
				std::thread::sleep(Duration::from_millis(5));
			}
		};
		std::thread::sleep(EVERY * 2);
		assert_eq!(heard.borrow().away, None, "nothing is known yet");
		attention.place(Place::default());
		wait(Some(false));
		wait(Some(true));
		// It moves into a window of its own, which is given a moment to come up.
		attention.place(Place {
			main: Some((0, [0, 0, 100, 100])),
			popped_out: Some("No such window".into()),
		});
		wait(Some(false));
		wait(Some(true));
		drop(attention);
		wait(None);
	}
}
