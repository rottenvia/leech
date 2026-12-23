//! Listening on Spotify. The desktop app's media session gives the exact position and pause
//! state within a second; the linked account, when there is one, adds the track id and cover
//! that make Discord show its Spotify card. Playback on another device comes from the linked
//! account alone.
use client_core::auth::Failure;
use discord_protocol::spotify::Activity;
use platform::now_playing::NowPlaying;
use std::{
	sync::Arc,
	time::{Duration, Instant},
};
use tokio::sync::watch;

/// How often the desktop app is asked: a local call, and a pause or seek shows within it.
const TICK: Duration = Duration::from_secs(1);
/// Linked-account refresh while the desktop app keeps reporting the same track.
const REFRESH: Duration = Duration::from_secs(60);
/// Retry while the linked account still reports another track than the desktop app.
const CATCH_UP: Duration = Duration::from_secs(3);
/// A start that moved less than this is the same playback, not a seek: no new presence.
const DRIFT_MS: u64 = 1500;

pub async fn run(
	api: Arc<discord_api::DiscordApi>,
	user: model::Id,
	// The third says the linked accounts changed.
	(mut presence, mut share, accounts): (
		watch::Receiver<model::OwnPresence>,
		watch::Receiver<bool>,
		Arc<tokio::sync::Notify>,
	),
	activity: watch::Sender<Option<Activity>>,
	ctx: eframe::egui::Context,
) {
	let Ok(mut playback) = discord_api::spotify::Playback::new() else {
		return;
	};
	// The linked account's last track, artists alone in its state.
	let mut linked: Option<Activity> = None;
	// The linked account reports nothing for the track the app plays: a private session or
	// an ad, which are never shared.
	let mut hidden = false;
	let mut asked_about: Option<String> = None;
	let mut next_poll = Instant::now();
	loop {
		if api.stopped() {
			publish(&activity, None, &ctx);
			return;
		}
		if presence.borrow_and_update().status == model::PresenceStatus::Invisible {
			publish(&activity, None, &ctx);
			playback.clear_token();
			if presence.changed().await.is_err() {
				return;
			}
			continue;
		}
		let local = tokio::task::spawn_blocking(platform::now_playing::spotify)
			.await
			.ok()
			.flatten();
		let title = local.as_ref().map(|local| local.title.clone());
		if title != asked_about || Instant::now() >= next_poll {
			// Let the next track arrive before replacing the current activity.
			// A zero timeout at track end used to cancel the poll and clear presence.
			let deadline = poll_timeout(remaining(&activity));
			let result = tokio::select! {
				biased;
				changed = presence.changed() => {
					if changed.is_err() { publish(&activity, None, &ctx); return; }
					continue;
				}
				result = tokio::time::timeout(deadline, playback.poll(&api, user)) => {
					result.unwrap_or(Err(Failure::Network))
				}
			};
			match result {
				Ok(Some(found)) => {
					hidden = false;
					linked = Some(found);
				}
				// Paused: the account reports nothing, but the app still shows the track.
				Ok(None) if local.as_ref().is_some_and(|local| !local.playing) => {}
				Ok(None) => {
					hidden = local.is_some() && playback.linked();
					linked = None;
				}
				// No answer: the app alone still knows what plays, and what the account hid stays so.
				Err(_) => {}
			}
			asked_about = title;
			let behind = local.as_ref().is_some_and(|local| {
				local.playing
					&& !linked
						.as_ref()
						.is_some_and(|found| same_track(found, local))
			});
			next_poll = Instant::now()
				+ match &local {
					Some(_) if behind && playback.linked() => CATCH_UP,
					Some(_) => REFRESH,
					None => {
						remaining(&activity).clamp(Duration::from_secs(1), Duration::from_secs(15))
					}
				};
		}
		let next = compose(
			local.as_ref(),
			linked.as_ref(),
			hidden,
			*share.borrow_and_update(),
			now_ms(),
		);
		publish(&activity, next, &ctx);
		tokio::select! {
			changed = presence.changed() => {
				if changed.is_err() { publish(&activity, None, &ctx); return; }
			}
			changed = share.changed() => if changed.is_err() { return },
			_ = accounts.notified() => {
				playback.reread();
				next_poll = Instant::now();
			}
			_ = tokio::time::sleep(TICK) => {}
		}
	}
}

/// What to share. The app's own timing wins whenever it has one; a track it alone knows is
/// shared only with game activity sharing on, as it is the app the user registered.
fn compose(
	local: Option<&NowPlaying>,
	linked: Option<&Activity>,
	hidden: bool,
	share: bool,
	now_ms: u64,
) -> Option<Activity> {
	let Some(local) = local else {
		// Playing on another device: the linked account's own timing.
		return linked.cloned();
	};
	let found = linked.filter(|found| same_track(found, local));
	let base = match found {
		Some(found) => found.clone(),
		None if share && !hidden => Activity::local(&local.title, &local.artist, &local.album)?,
		None => return None,
	};
	base.timed(local.position_ms, local.duration_ms, local.playing, now_ms)
		// The app gave no timeline: the linked account's timing, while it plays.
		.or_else(|| found.filter(|_| local.playing).cloned())
}

fn same_track(activity: &Activity, local: &NowPlaying) -> bool {
	activity
		.details
		.trim()
		.eq_ignore_ascii_case(local.title.trim())
}

fn now_ms() -> u64 {
	std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.unwrap_or_default()
		.as_millis()
		.min(u128::from(u64::MAX)) as u64
}

fn remaining(activity: &watch::Sender<Option<Activity>>) -> Duration {
	let now = now_ms();
	activity
		.borrow()
		.as_ref()
		.and_then(|a| a.timestamps.end)
		.map_or(Duration::from_secs(30), |end| {
			Duration::from_millis(end.saturating_sub(now))
		})
}

/// A playing track re-timed by less than [`DRIFT_MS`] is the same playback: Discord is not
/// told again for clock jitter.
fn same_playback(current: &Activity, next: &Activity) -> bool {
	current.details == next.details
		&& current.state == next.state
		&& current.sync_id == next.sync_id
		&& current.assets == next.assets
		&& current
			.timestamps
			.end
			.map(|end| end - current.timestamps.start.unwrap_or(end))
			== next
				.timestamps
				.end
				.map(|end| end - next.timestamps.start.unwrap_or(end))
		&& matches!(
			(current.timestamps.start, next.timestamps.start),
			(Some(a), Some(b)) if a.abs_diff(b) < DRIFT_MS
		)
}

fn publish(
	sender: &watch::Sender<Option<Activity>>,
	next: Option<Activity>,
	ctx: &eframe::egui::Context,
) {
	if sender.send_if_modified(|current| {
		let same = match (current.as_ref(), next.as_ref()) {
			(Some(current), Some(next)) => current == next || same_playback(current, next),
			(None, None) => true,
			_ => false,
		};
		if same {
			return false;
		}
		*current = next;
		true
	}) {
		ctx.request_repaint();
	}
}

fn poll_timeout(remaining: Duration) -> Duration {
	remaining.clamp(Duration::from_secs(10), Duration::from_secs(30))
}

#[cfg(all(debug_assertions, feature = "demo"))]
pub fn debug_check() {
	for remaining in [
		Duration::ZERO,
		Duration::from_millis(1),
		Duration::from_secs(5),
	] {
		assert_eq!(poll_timeout(remaining), Duration::from_secs(10));
	}
	assert_eq!(
		poll_timeout(Duration::from_secs(90)),
		Duration::from_secs(30)
	);
	let now = 1_800_000_000_000;
	let track = |position_ms, playing| NowPlaying {
		title: "Synthetic track".into(),
		artist: "Synthetic artist".into(),
		album: "Synthetic album".into(),
		position_ms,
		duration_ms: 210_000,
		playing,
	};
	// The app alone: shared only with game activity sharing on.
	assert!(compose(Some(&track(164_000, true)), None, false, false, now).is_none());
	let playing = compose(Some(&track(164_000, true)), None, false, true, now).unwrap();
	assert_eq!(playing.timestamps.start, Some(now - 164_000));
	assert_eq!(playing.timestamps.end, Some(now - 164_000 + 210_000));
	// Paused at 2:55: no running clock, the place kept in the text.
	let paused = compose(Some(&track(175_000, false)), None, false, true, now).unwrap();
	assert_eq!(paused.timestamps.start, None);
	assert_eq!(
		model::paused_playback(&paused.state),
		Some(("Synthetic artist", 175_000, 210_000))
	);
	assert!(paused.display().valid());
	// A private session or an ad on a linked account is never shared.
	assert!(compose(Some(&track(164_000, true)), None, true, true, now).is_none());
	// Clock jitter is not a new presence; a seek is.
	let later = compose(Some(&track(165_000, true)), None, false, true, now + 1_400).unwrap();
	assert!(same_playback(&playing, &later));
	let seek = compose(Some(&track(30_000, true)), None, false, true, now).unwrap();
	assert!(!same_playback(&playing, &seek));
	assert!(!same_playback(&playing, &paused));
}
