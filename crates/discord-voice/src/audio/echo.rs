//! Worker-owned speech processing; never runs in device callbacks.
use model::voice_settings::{NoiseSuppression, Processing, VoiceProcessing};
use nnnoiseless::DenoiseState;
use sonora::{
	AudioProcessing, Config, StreamConfig,
	config::{AdaptiveDigital, EchoCanceller, GainController2, NoiseSuppressionLevel},
};
use std::{
	sync::mpsc,
	time::{Duration, Instant},
};

#[path = "deepfilter.rs"]
mod deepfilter;
use deepfilter::DeepFilter;

pub struct Echo {
	processor: AudioProcessing,
	gain: Option<AudioProcessing>,
	noise: Option<Denoiser>,
	/// DeepFilterNet unpacking on its own thread; RNNoise runs until it arrives.
	loading: Option<mpsc::Receiver<Box<DeepFilter>>>,
	settings: Processing,
}

/// What the microphone picked up in one frame, before noise suppression and gain.
pub struct Heard {
	pub noise_time: Duration,
	pub level_db: f32,
	/// Whether the noise suppressor hears a voice; `None` without one that can tell.
	pub speech: Option<bool>,
}
impl Heard {
	/// The level the input gate judges. Automatic sensitivity goes by the voice alone, so a
	/// quiet talker opens it and a loud fan does not. Either way it runs ahead of the
	/// suppressor's own delay, and a word's first sound finds the gate open.
	pub fn gate_level(&self, automatic: bool) -> f32 {
		match self.speech.filter(|_| automatic) {
			Some(true) => 0.0,
			Some(false) => -100.0,
			None => self.level_db,
		}
	}
}

enum Denoiser {
	RnNoise {
		state: Box<DenoiseState<'static>>,
		/// RNNoise answers one hop late; the original mixed back in has to wait as long.
		previous: Box<[f32; 480]>,
	},
	DeepFilter(Box<DeepFilter>),
}
impl Denoiser {
	fn rnnoise() -> Self {
		let mut state = DenoiseState::new();
		state.process_frame(&mut [0.0; 480], &[0.0; 480]);
		Self::RnNoise {
			state,
			previous: Box::new([0.0; 480]),
		}
	}
	fn reset(&mut self) {
		match self {
			Self::RnNoise { .. } => *self = Self::rnnoise(),
			Self::DeepFilter(model) => model.reset(),
		}
	}
	/// Cleans one hop, keeping `floor` of the original. Returns whether it holds a voice.
	fn process(&mut self, hop: &mut [f32; 480], floor: f32) -> bool {
		match self {
			Self::RnNoise { state, previous } => {
				let input = hop.map(|s| (s * 32768.0).clamp(-32768.0, 32767.0));
				let original = std::mem::replace(&mut **previous, *hop);
				let voice = state.process_frame(hop, &input);
				for (sample, original) in hop.iter_mut().zip(original) {
					*sample = *sample / 32768.0 * (1.0 - floor) + original * floor;
				}
				voice > 0.5
			}
			Self::DeepFilter(model) => model.process(hop, floor) > -10.0,
		}
	}
}

fn processor(config: Config) -> AudioProcessing {
	AudioProcessing::builder()
		.config(config)
		.capture_config(StreamConfig::new(48_000, 1))
		.render_config(StreamConfig::new(48_000, 1))
		.build()
}
impl Echo {
	pub fn new() -> Self {
		Self {
			processor: processor(Config {
				echo_canceller: Some(EchoCanceller::default()),
				..Default::default()
			}),
			gain: None,
			noise: None,
			loading: None,
			settings: VoiceProcessing::from_legacy(false).effective(),
		}
	}

	pub fn configure(&mut self, settings: Processing) -> Result<(), &'static str> {
		if !settings.is_valid() {
			return Err("Invalid microphone processing settings");
		}
		if settings == self.settings {
			return Ok(());
		}
		if settings.suppression != self.settings.suppression {
			self.loading = None;
			self.noise = matches!(
				settings.suppression,
				NoiseSuppression::RnNoise | NoiseSuppression::DeepFilter
			)
			.then(Denoiser::rnnoise);
			match settings.suppression {
				NoiseSuppression::DeepFilter => {
					let (ready, loading) = mpsc::sync_channel(1);
					self.loading = Some(loading);
					// A thread that cannot start drops the sender, which `poll_model` notices.
					let _ = std::thread::Builder::new()
						.name("noise-model".into())
						.spawn(move || {
							let _ = ready.send(Box::new(DeepFilter::new()));
						});
				}
				NoiseSuppression::RnNoise => note("RNNoise"),
				NoiseSuppression::WebRtc => note("WebRTC"),
				NoiseSuppression::Off => {}
			}
		}
		if settings.echo_cancellation != self.settings.echo_cancellation
			|| (settings.suppression == NoiseSuppression::WebRtc)
				!= (self.settings.suppression == NoiseSuppression::WebRtc)
			|| settings.suppression_level != self.settings.suppression_level
		{
			self.processor.apply_config(Config {
				echo_canceller: settings.echo_cancellation.then(EchoCanceller::default),
				noise_suppression: (settings.suppression == NoiseSuppression::WebRtc).then(|| {
					sonora::config::NoiseSuppression {
						level: match settings.suppression_level {
							0 => NoiseSuppressionLevel::Low,
							1 => NoiseSuppressionLevel::Moderate,
							2 => NoiseSuppressionLevel::High,
							_ => NoiseSuppressionLevel::VeryHigh,
						},
						..Default::default()
					}
				}),
				..Default::default()
			});
		}
		if settings.automatic_gain && self.gain.is_none() {
			// Digital-only AGC runs after the chosen denoiser. It never changes OS mic gain.
			self.gain = Some(processor(Config {
				gain_controller2: Some(GainController2 {
					adaptive_digital: Some(AdaptiveDigital {
						max_gain_db: 20.0,
						initial_gain_db: 0.0,
						..Default::default()
					}),
					..Default::default()
				}),
				..Default::default()
			}));
		} else if !settings.automatic_gain {
			self.gain = None;
		}
		self.settings = settings;
		Ok(())
	}

	/// Takes DeepFilterNet over from RNNoise once it is unpacked.
	fn poll_model(&mut self) {
		let Some(loading) = &self.loading else {
			return;
		};
		match loading.try_recv() {
			Ok(model) => {
				self.noise = Some(Denoiser::DeepFilter(model));
				note("DeepFilterNet");
			}
			Err(mpsc::TryRecvError::Empty) => return,
			Err(mpsc::TryRecvError::Disconnected) => note("RNNoise, DeepFilterNet did not load"),
		}
		self.loading = None;
	}

	/// Waits for the model, so an offline check hears the suppressor it asked for.
	#[allow(dead_code)]
	pub fn finish_loading(&mut self) {
		while self.loading.is_some() {
			std::thread::sleep(Duration::from_millis(1));
			self.poll_model();
		}
	}

	pub fn reset(&mut self) {
		let config = StreamConfig::new(48_000, 1);
		self.processor.initialize(config, config, config, config);
		if let Some(gain) = &mut self.gain {
			gain.initialize(config, config, config, config);
		}
		if let Some(noise) = &mut self.noise {
			noise.reset();
		}
	}

	pub fn render(&mut self, frame: &[f32; 960]) -> Result<(), &'static str> {
		if !self.settings.echo_cancellation {
			return Ok(());
		}
		let mut output = [0.0; 480];
		for chunk in frame.as_chunks::<480>().0 {
			self.processor
				.process_render_f32(&[chunk], &mut [&mut output])
				.map_err(|_| "Echo cancellation could not process speaker audio")?;
		}
		Ok(())
	}

	pub fn capture(
		&mut self,
		frame: &mut [f32; 960],
		time_noise: bool,
	) -> Result<Heard, &'static str> {
		self.poll_model();
		for sample in frame.iter_mut() {
			*sample = if sample.is_finite() {
				sample.clamp(-1.0, 1.0)
			} else {
				0.0
			};
		}
		let mut noise_time = Duration::ZERO;
		let mut speech = None;
		let floor = 10.0_f32.powf(-f32::from(self.settings.noise_reduction_db) / 20.0);
		// WebRTC suppresses inside the echo canceller, so only the raw frame is untouched.
		let raw = (self.settings.suppression == NoiseSuppression::WebRtc).then_some(*frame);
		let mut unsuppressed = [0.0; 960];
		for (chunk, unsuppressed) in frame
			.as_chunks_mut::<480>()
			.0
			.iter_mut()
			.zip(unsuppressed.as_chunks_mut::<480>().0)
		{
			let mut output = *chunk;
			if self.settings.echo_cancellation
				|| self.settings.suppression == NoiseSuppression::WebRtc
			{
				self.processor
					.set_stream_delay_ms(0)
					.map_err(|_| "Echo cancellation delay is invalid")?;
				self.processor
					.process_capture_f32(&[chunk], &mut [&mut output])
					.map_err(|_| "Microphone processing failed")?;
			}
			*unsuppressed = output;
			if let Some(noise) = &mut self.noise {
				let start = time_noise.then(Instant::now);
				speech = Some(noise.process(&mut output, floor) || speech == Some(true));
				for sample in &mut output {
					*sample = sample.clamp(-1.0, 1.0);
				}
				if let Some(start) = start {
					noise_time += start.elapsed();
				}
			}
			chunk.copy_from_slice(&output);
		}
		if let Some(gain) = &mut self.gain {
			for chunk in frame.as_chunks_mut::<480>().0 {
				let mut output = [0.0; 480];
				gain.process_capture_f32(&[chunk], &mut [&mut output])
					.map_err(|_| "Automatic gain processing failed")?;
				chunk.copy_from_slice(&output);
			}
		}
		for sample in frame {
			*sample = if sample.is_finite() {
				sample.clamp(-1.0, 1.0)
			} else {
				0.0
			};
		}
		Ok(Heard {
			noise_time,
			level_db: crate::activity::level_db(raw.as_ref().unwrap_or(&unsuppressed)),
			speech,
		})
	}
}

/// Which suppressor runs, for the connection journal.
fn note(name: &str) {
	client_core::journal::note("voice", format!("noise suppression: {name}"));
}

#[cfg(test)]
mod tests {
	use super::deepfilter::{
		DELAY,
		tests::{db, hiss, voice},
	};
	use super::*;
	use crate::activity::InputGate;

	/// What the call would send of a voice at `level` under hiss, and the clean voice, aligned.
	fn sent(level: f32, noise: f32, settings: Processing) -> (Vec<f32>, Vec<f32>) {
		const LENGTH: usize = 6 * 48_000;
		let clean: Vec<f32> = voice(LENGTH).iter().map(|sample| sample * level).collect();
		let mut audio: Vec<f32> = clean
			.iter()
			.zip(hiss(LENGTH))
			.map(|(voice, hiss)| voice + noise * hiss)
			.collect();
		let mut echo = Echo::new();
		echo.configure(settings).unwrap();
		echo.finish_loading();
		assert!(matches!(echo.noise, Some(Denoiser::DeepFilter(_))));
		let mut gate = InputGate::default();
		for frame in audio.as_chunks_mut::<960>().0 {
			let heard = echo.capture(frame, false).unwrap();
			let level = heard.gate_level(settings.is_automatic());
			gate.apply(frame, level, settings.sensitivity_db);
		}
		audio.drain(..DELAY);
		(audio, clean)
	}
	/// How much of the clean voice is left, as a factor.
	fn kept(audio: &[f32], clean: &[f32]) -> f32 {
		let both: f32 = audio.iter().zip(clean).map(|(a, c)| a * c).sum();
		both / clean.iter().map(|c| c * c).sum::<f32>()
	}

	#[test]
	fn quiet_speech_survives_whole_and_pauses_go_quiet() {
		let settings = Processing {
			echo_cancellation: false,
			automatic_gain: false,
			..Default::default()
		};
		// From a normal voice down to one far below the old -55 dBFS gate.
		for level in [1.0, 0.1, 0.03] {
			let noise = level * 0.01;
			let (audio, clean) = sent(level, noise, settings);
			for second in [3, 5] {
				let word = second * 48_000..second * 48_000 + 44_000;
				let whole = kept(&audio[word.clone()], &clean[word.clone()]);
				assert!(whole > 0.85, "voice at {level}: {whole}");
				// The first 60 ms of the word, from silence.
				let onset = word.start..word.start + 2880;
				let onset = kept(&audio[onset.clone()], &clean[onset]);
				assert!(onset > 0.7, "onset at {level}: {onset}");
			}
			let pause = db(&audio[4 * 48_000 + 24_000..5 * 48_000 - 2400]);
			let before = 20.0 * (noise / 3.0_f32.sqrt()).log10();
			assert!(
				pause < before - 20.0,
				"pause at {level}: {before} -> {pause}"
			);
		}
	}

	#[test]
	fn strength_is_the_most_noise_goes_down_and_gain_does_not_undo_it() {
		let noise = 0.02;
		let before = 20.0 * (noise / 3.0_f32.sqrt()).log10();
		let pause = |settings| {
			let (audio, _) = sent(1.0, noise, settings);
			db(&audio[4 * 48_000 + 24_000..5 * 48_000 - 2400]) - before
		};
		let open = Processing {
			echo_cancellation: false,
			automatic_gain: false,
			sensitivity_db: None,
			..Default::default()
		};
		for reduction in [0, 12, 24] {
			let settings = Processing {
				noise_reduction_db: reduction,
				..open
			};
			let change = pause(settings);
			assert!(
				(change + f32::from(reduction)).abs() < 1.5,
				"{reduction} dB asked, {change} dB heard"
			);
		}
		let gained = pause(Processing {
			automatic_gain: true,
			..open
		});
		assert!(gained < -12.0, "automatic gain leaves {gained} dB");
	}
}
