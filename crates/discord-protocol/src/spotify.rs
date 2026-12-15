//! Spotify Web API playback projected into an unofficial Discord listening presence.
//! Wire reference: discord.py-self/discord/activity.py Spotify; session_id is receive-only.
use crate::{
	DecodeError,
	rpc::{Assets, Timestamps},
};
use model::{ActivityImage, Id, RichActivity};
use serde::{Deserialize, Serialize};

pub const MAX_PLAYBACK_BYTES: usize = 64 * 1024;

/// Listening on Spotify. A linked account adds the track id, cover and party, which Discord
/// shows as its Spotify card; a track read from the desktop app alone has none of them.
/// A paused track has no timestamps: its stopped position travels in `state`
/// ([`model::paused_state`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Activity {
	name: &'static str,
	#[serde(rename = "type")]
	kind: u8,
	pub details: String,
	pub state: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub sync_id: Option<String>,
	#[serde(skip_serializing_if = "untimed")]
	pub timestamps: Timestamps,
	pub assets: Assets,
	#[serde(skip_serializing_if = "Option::is_none")]
	party: Option<Party>,
	#[serde(skip_serializing_if = "Option::is_none")]
	flags: Option<u8>,
}

fn untimed(timestamps: &Timestamps) -> bool {
	timestamps.start.is_none() && timestamps.end.is_none()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct Party {
	id: String,
}

impl Activity {
	pub fn validate(&self) -> Result<(), DecodeError> {
		let linked = match (&self.sync_id, &self.party, self.flags) {
			(Some(id), Some(party), Some(48)) => {
				spotify_id(id)
					&& party
						.id
						.strip_prefix("spotify:")
						.and_then(|id| id.parse::<Id>().ok())
						.is_some()
			}
			(None, None, None) => true,
			_ => false,
		};
		let timed = match (self.timestamps.start, self.timestamps.end) {
			(Some(start), Some(end)) => end > start,
			(None, None) => model::paused_playback(&self.state).is_some(),
			_ => false,
		};
		if self.name != "Spotify"
			|| self.kind != 2
			|| !linked
			|| !timed || self.details.len() > 512
			|| self.state.len() > 512
			|| !self.display().valid()
			|| self.assets.small_image.is_some()
			|| self.assets.small_text.is_some()
			|| self
				.assets
				.large_text
				.as_ref()
				.is_some_and(|s| text(s).as_deref() != Some(s.as_str()))
			|| self
				.assets
				.large_image
				.as_ref()
				.is_some_and(|s| image(s).is_none())
		{
			return Err(DecodeError);
		}
		Ok(())
	}

	/// A track read from the Spotify desktop app alone, before [`Self::timed`] places it.
	pub fn local(title: &str, artists: &str, album: &str) -> Option<Self> {
		Some(Self {
			name: "Spotify",
			kind: 2,
			details: text(title)?,
			state: text(artists)?,
			sync_id: None,
			timestamps: Timestamps::default(),
			assets: Assets {
				large_text: text(album),
				..Assets::default()
			},
			party: None,
			flags: None,
		})
	}

	/// Timing from the player itself: a playing track runs from `now - position`; a paused one
	/// drops its timestamps and keeps its place in the text, so nothing moves on.
	/// `self` must carry the artists alone in `state`, as [`decode_playback`] and
	/// [`Self::local`] leave it.
	pub fn timed(
		&self,
		position_ms: u64,
		duration_ms: u64,
		playing: bool,
		now_ms: u64,
	) -> Option<Self> {
		if duration_ms == 0 || position_ms > duration_ms {
			return None;
		}
		let mut timed = self.clone();
		if playing {
			let start = now_ms.checked_sub(position_ms)?;
			timed.timestamps = Timestamps {
				start: Some(start),
				end: Some(start.checked_add(duration_ms)?),
			};
		} else {
			timed.timestamps = Timestamps::default();
			timed.state = model::paused_state(&self.state, position_ms, duration_ms);
		}
		timed.validate().ok()?;
		Some(timed)
	}

	pub fn display(&self) -> RichActivity {
		RichActivity {
			kind: 2,
			name: "Spotify".into(),
			details: Some(self.details.clone()),
			state: Some(self.state.clone()),
			image: self.assets.large_image.as_deref().and_then(image),
			small_image: None,
			started_at: self.timestamps.start,
			ends_at: self.timestamps.end,
		}
	}
}

fn spotify_id(id: &str) -> bool {
	id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn image(key: &str) -> Option<ActivityImage> {
	if key.len() != 48 {
		return None;
	}
	let image = ActivityImage::Spotify(key.strip_prefix("spotify:")?.to_owned());
	image.valid().then_some(image)
}

fn text(value: &str) -> Option<String> {
	let value: String = value
		.chars()
		.filter(|c| !c.is_control())
		.take(128)
		.collect();
	let value = value.trim();
	(!value.is_empty()).then(|| value.to_owned())
}

#[derive(Deserialize)]
struct Playback<'a> {
	is_playing: bool,
	device: Option<Device>,
	progress_ms: Option<u64>,
	currently_playing_type: String,
	#[serde(borrow)]
	item: Option<&'a serde_json::value::RawValue>,
}
#[derive(Deserialize)]
struct Device {
	is_private_session: bool,
}
#[derive(Deserialize)]
struct Track {
	id: Option<String>,
	name: String,
	duration_ms: u64,
	is_local: bool,
	#[serde(rename = "type")]
	kind: String,
	artists: Vec<Artist>,
	album: Album,
}
#[derive(Deserialize)]
struct Artist {
	name: String,
}
#[derive(Deserialize)]
struct Album {
	name: String,
	images: Vec<Image>,
}
#[derive(Deserialize)]
struct Image {
	url: String,
}

/// Only ordinary public tracks are shared. Paused, private, local, ad and episode playback clears.
pub fn decode_playback(
	bytes: &[u8],
	user: Id,
	now_ms: u64,
) -> Result<Option<Activity>, DecodeError> {
	if bytes.len() > MAX_PLAYBACK_BYTES || user.0 == 0 || now_ms > model::MAX_ACTIVITY_TIMESTAMP {
		return Err(DecodeError);
	}
	let playback: Playback<'_> = serde_json::from_slice(bytes).map_err(|_| DecodeError)?;
	if !playback.is_playing
		|| playback.currently_playing_type != "track"
		|| playback
			.device
			.is_none_or(|device| device.is_private_session)
	{
		return Ok(None);
	}
	let (Some(item), Some(progress)) = (playback.item, playback.progress_ms) else {
		return Ok(None);
	};
	let track: Track = serde_json::from_str(item.get()).map_err(|_| DecodeError)?;
	if track.is_local || track.kind != "track" {
		return Ok(None);
	}
	if track.artists.len() > 64
		|| track.album.images.len() > 8
		|| track.duration_ms > 24 * 60 * 60 * 1000
	{
		return Err(DecodeError);
	}
	let Some(id) = track.id.filter(|id| spotify_id(id)) else {
		return Ok(None);
	};
	if progress >= track.duration_ms {
		return Ok(None);
	}
	let start = now_ms.checked_sub(progress).ok_or(DecodeError)?;
	let end = start.checked_add(track.duration_ms).ok_or(DecodeError)?;
	let artists = track
		.artists
		.iter()
		.take(5)
		.map(|a| a.name.replace(';', ""))
		.collect::<Vec<_>>()
		.join("; ");
	let activity = Activity {
		name: "Spotify",
		kind: 2,
		flags: Some(48),
		details: text(&track.name).ok_or(DecodeError)?,
		state: text(&artists).ok_or(DecodeError)?,
		sync_id: Some(id),
		timestamps: Timestamps {
			start: Some(start),
			end: Some(end),
		},
		party: Some(Party {
			id: format!("spotify:{user}"),
		}),
		assets: Assets {
			large_text: text(&track.album.name),
			large_image: track.album.images.iter().find_map(|art| {
				let id = art.url.strip_prefix("https://i.scdn.co/image/")?;
				let key = format!("spotify:{id}");
				image(&key).map(|_| key)
			}),
			..Assets::default()
		},
	};
	activity.validate()?;
	Ok(Some(activity))
}

#[cfg(test)]
mod tests {
	use super::Activity;

	#[test]
	fn a_track_from_the_desktop_app_alone_plays_and_pauses_in_place() {
		let now = 1_800_000_000_000;
		let track =
			Activity::local("Synthetic track", "Synthetic artist", "Synthetic album").unwrap();
		let playing = track.timed(164_000, 210_000, true, now).unwrap();
		assert_eq!(playing.timestamps.start, Some(now - 164_000));
		let wire = serde_json::to_value(&playing).unwrap();
		assert_eq!(wire["type"], 2);
		assert!(wire.get("sync_id").is_none() && wire.get("party").is_none());
		let paused = track.timed(175_000, 210_000, false, now).unwrap();
		let wire = serde_json::to_value(&paused).unwrap();
		assert!(wire.get("timestamps").is_none());
		assert_eq!(
			wire["state"],
			"Synthetic artist \u{b7} \u{23f8} 2:55 / 3:30"
		);
		assert!(track.timed(1, 0, true, now).is_none());
		// Neither timed nor paused is not a listening activity.
		assert!(track.validate().is_err());
	}
}
