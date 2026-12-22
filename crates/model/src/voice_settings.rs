//! Device-local microphone processing. Profiles leave the user's custom settings intact.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputProfile {
	#[default]
	VoiceIsolation,
	Studio,
	Custom,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum NoiseSuppression {
	Off,
	/// DeepFilterNet. Settings saved while RNNoise was the default name it "RnNoise" and move
	/// here; choosing RNNoise since is saved under a name of its own.
	#[default]
	#[serde(alias = "RnNoise")]
	DeepFilter,
	#[serde(rename = "RnNoiseChosen")]
	RnNoise,
	WebRtc,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Processing {
	pub suppression: NoiseSuppression,
	/// WebRTC suppression strength, from low (0) through very high (3).
	pub suppression_level: u8,
	/// The most DeepFilterNet and RNNoise turn noise down, in dB. The rest of the original stays.
	pub noise_reduction_db: u8,
	pub echo_cancellation: bool,
	pub automatic_gain: bool,
	/// None is an open microphone; otherwise a dBFS threshold with a short release hold.
	pub sensitivity_db: Option<i16>,
	/// The noise suppressor's ear for voices opens the microphone instead of the threshold.
	/// Settings saved before this existed are automatic at the old default threshold.
	pub automatic_sensitivity: Option<bool>,
}
/// The threshold before anyone moves it.
pub const DEFAULT_SENSITIVITY: i16 = -55;
/// The strongest noise reduction offered: a hundredth of the noise stays.
pub const MAX_NOISE_REDUCTION: u8 = 40;
impl Default for Processing {
	fn default() -> Self {
		Self {
			suppression: NoiseSuppression::DeepFilter,
			suppression_level: 2,
			noise_reduction_db: 24,
			echo_cancellation: true,
			automatic_gain: true,
			sensitivity_db: Some(DEFAULT_SENSITIVITY),
			automatic_sensitivity: None,
		}
	}
}
impl Processing {
	pub fn is_valid(self) -> bool {
		self.suppression_level <= 3
			&& self.noise_reduction_db <= MAX_NOISE_REDUCTION
			&& self.sensitivity_db.is_none_or(|db| (-80..=0).contains(&db))
	}
	pub fn is_automatic(self) -> bool {
		self.automatic_sensitivity
			.unwrap_or(self.sensitivity_db == Some(DEFAULT_SENSITIVITY))
	}
	pub fn studio() -> Self {
		Self {
			suppression: NoiseSuppression::Off,
			suppression_level: 0,
			echo_cancellation: false,
			automatic_gain: false,
			sensitivity_db: None,
			..Self::default()
		}
	}
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceProcessing {
	pub profile: InputProfile,
	pub custom: Processing,
}
impl VoiceProcessing {
	pub fn effective(self) -> Processing {
		match self.profile {
			// The strength slider works under both profiles that suppress noise.
			InputProfile::VoiceIsolation => Processing {
				noise_reduction_db: self.custom.noise_reduction_db,
				..Processing::default()
			},
			InputProfile::Studio => Processing::studio(),
			InputProfile::Custom => self.custom,
		}
	}
	pub fn from_legacy(noise_suppression: bool) -> Self {
		Self {
			profile: InputProfile::Custom,
			custom: Processing {
				suppression: if noise_suppression {
					NoiseSuppression::DeepFilter
				} else {
					NoiseSuppression::Off
				},
				echo_cancellation: true,
				..Processing::studio()
			},
		}
	}
	/// Editing a preset starts from its visible values, rather than hidden custom values.
	pub fn edit(&mut self) -> &mut Processing {
		if self.profile != InputProfile::Custom {
			self.custom = self.effective();
		}
		self.profile = InputProfile::Custom;
		&mut self.custom
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_old_defaults_move_to_the_new_ones_and_choices_stay() {
		let load = |suppression: &str, sensitivity: &str| -> Processing {
			serde_json::from_str(&format!(
				r#"{{"suppression":"{suppression}","suppression_level":2,"echo_cancellation":true,
				"automatic_gain":true,"sensitivity_db":{sensitivity}}}"#
			))
			.unwrap()
		};
		let old = load("RnNoise", "-55");
		assert_eq!(old, Processing::default());
		assert!(old.is_automatic());
		assert!(!load("RnNoise", "-35").is_automatic());
		assert!(!load("RnNoise", "null").is_automatic());
		assert_eq!(load("Off", "-55").suppression, NoiseSuppression::Off);
		for suppression in [
			NoiseSuppression::Off,
			NoiseSuppression::DeepFilter,
			NoiseSuppression::RnNoise,
			NoiseSuppression::WebRtc,
		] {
			let saved = serde_json::to_string(&suppression).unwrap();
			assert_eq!(
				serde_json::from_str::<NoiseSuppression>(&saved).unwrap(),
				suppression
			);
		}
	}
}
