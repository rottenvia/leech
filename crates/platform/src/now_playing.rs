//! What the Spotify desktop app is playing, read from the system media session (the same
//! source as the Windows volume flyout): exact position and pause state, no network.

/// One track as the player reports it right now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NowPlaying {
	pub title: String,
	pub artist: String,
	pub album: String,
	/// Playback position at the moment of the call, in milliseconds.
	pub position_ms: u64,
	pub duration_ms: u64,
	pub playing: bool,
}

/// `None` when Spotify is not running, has no track loaded or the platform has no media
/// session. Blocking: call it off the UI and async threads.
pub fn spotify() -> Option<NowPlaying> {
	native::spotify()
}

/// Where a playing track is now, given what the player reported and how long ago.
/// The player only reports on changes, so a playing track moves on from its last report.
fn position_now(reported_ms: u64, age_ms: u64, duration_ms: u64, playing: bool) -> u64 {
	let position = if playing {
		reported_ms.saturating_add(age_ms)
	} else {
		reported_ms
	};
	position.min(duration_ms)
}

#[cfg(target_os = "windows")]
mod native {
	use super::{NowPlaying, position_now};
	use windows::Media::Control::{
		GlobalSystemMediaTransportControlsSessionManager as Manager,
		GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
	};

	/// 100-nanosecond ticks between 1601-01-01 (Windows time) and 1970-01-01 (Unix time).
	const UNIX_EPOCH_TICKS: i64 = 116_444_736_000_000_000;

	struct Com;
	impl Drop for Com {
		fn drop(&mut self) {
			// SAFETY: balances the successful initialization below, on the same thread.
			#[allow(unsafe_code)]
			unsafe {
				windows::Win32::System::Com::CoUninitialize();
			}
		}
	}

	pub fn spotify() -> Option<NowPlaying> {
		use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
		// SAFETY: plain thread initialization; the guard is declared first, so every WinRT
		// object below drops before it uninitializes.
		#[allow(unsafe_code)]
		let _com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
			.is_ok()
			.then_some(Com);
		read()
	}

	fn read() -> Option<NowPlaying> {
		let manager = Manager::RequestAsync().ok()?.get().ok()?;
		let sessions = manager.GetSessions().ok()?;
		// The desktop app reports `Spotify.exe`; the Store build `SpotifyAB.SpotifyMusic_…`.
		let session = (0..sessions.Size().ok()?)
			.filter_map(|index| sessions.GetAt(index).ok())
			.find(|session| {
				session
					.SourceAppUserModelId()
					.is_ok_and(|id| id.to_string().to_ascii_lowercase().contains("spotify"))
			})?;
		let media = session.TryGetMediaPropertiesAsync().ok()?.get().ok()?;
		let title = media.Title().ok()?.to_string();
		if title.trim().is_empty() {
			return None;
		}
		let timeline = session.GetTimelineProperties().ok()?;
		let ticks_ms = |ticks: i64| u64::try_from(ticks / 10_000).unwrap_or(0);
		let start = ticks_ms(timeline.StartTime().ok()?.Duration);
		let duration_ms = ticks_ms(timeline.EndTime().ok()?.Duration).saturating_sub(start);
		let reported = ticks_ms(timeline.Position().ok()?.Duration).saturating_sub(start);
		let playing = session.GetPlaybackInfo().ok()?.PlaybackStatus().ok()? == Status::Playing;
		let updated = timeline.LastUpdatedTime().ok()?.UniversalTime;
		let now = std::time::SystemTime::now()
			.duration_since(std::time::UNIX_EPOCH)
			.ok()?
			.as_millis();
		let updated_ms = u128::try_from((updated - UNIX_EPOCH_TICKS) / 10_000).unwrap_or(0);
		let age_ms = u64::try_from(now.saturating_sub(updated_ms)).unwrap_or(0);
		Some(NowPlaying {
			title,
			artist: media.Artist().map(|a| a.to_string()).unwrap_or_default(),
			album: media
				.AlbumTitle()
				.map(|a| a.to_string())
				.unwrap_or_default(),
			position_ms: position_now(reported, age_ms, duration_ms, playing),
			duration_ms,
			playing,
		})
	}
}

#[cfg(not(target_os = "windows"))]
mod native {
	pub fn spotify() -> Option<super::NowPlaying> {
		None
	}
}

#[cfg(test)]
mod tests {
	use super::position_now;

	#[test]
	fn a_playing_track_moves_on_from_its_last_report_and_a_paused_one_does_not() {
		assert_eq!(position_now(164_000, 11_000, 210_000, true), 175_000);
		assert_eq!(position_now(175_000, 60_000, 210_000, false), 175_000);
		// Never past the end, however stale the report.
		assert_eq!(position_now(200_000, 60_000, 210_000, true), 210_000);
	}
}

/// Reads the real Spotify app on this PC: `cargo test -p platform -- --ignored spotify_app`.
#[cfg(test)]
#[test]
#[ignore = "needs the Spotify app with a track loaded"]
fn the_spotify_app_on_this_pc_reports_its_track() {
	let first = spotify().expect("Spotify reports no track");
	assert!(first.duration_ms > 0, "no timeline: {first:?}");
	std::thread::sleep(std::time::Duration::from_secs(2));
	let second = spotify().expect("Spotify stopped reporting");
	let moved = second.position_ms.abs_diff(first.position_ms);
	if first.playing && second.playing {
		assert!((1500..2600).contains(&moved), "moved {moved} ms in 2 s");
	} else if !first.playing && !second.playing {
		assert_eq!(moved, 0);
	}
	eprintln!("{second:?}, moved {moved} ms in 2 s");
}
