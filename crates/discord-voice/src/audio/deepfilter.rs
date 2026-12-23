//! DeepFilterNet3 by Hendrik Schröter (MIT OR Apache-2.0), run by hand: a small encoder, a
//! gain per ERB band and a five-frame complex filter below 4.8 kHz, on 10 ms hops of 48 kHz
//! mono. The signal path follows libDF; the network follows the published ONNX graphs. No
//! inference runtime: it needs three kinds of layer, and the weights are the only cost.
//!
//! Tables are flat. Convolution data is `[channel][band]`; linear and GRU weights hold one
//! column of outputs per input, so every layer is "add scaled columns" and vectorizes.
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex, num_complex::Complex32};
use std::sync::Arc;

pub const HOP: usize = 480;
/// Samples the output lags the input: the window overlap and the model's two frames ahead.
#[cfg(test)]
pub const DELAY: usize = 3 * HOP;
const BINS: usize = HOP + 1;
const ERB: usize = 32;
/// Bins the complex filter covers.
const LOW: usize = 96;
/// Frames the complex filter spans, two of them after the filtered one.
const ORDER: usize = 5;
const CHANNELS: usize = 64;
const HIDDEN: usize = 256;
const EMBEDDING: usize = 512;
const NORM: f32 = 0.99;
/// The network hears best at one loudness: it misses speech much below -40 dBFS, where many
/// microphones sit, and turns some loud voices down. So it is shown a copy brought to `SHOWN`
/// dBFS, and the gains and filters it answers with apply to the original. A microphone quieter
/// than `QUIETEST` counts as that quiet.
const SHOWN: f32 = -28.0;
const QUIETEST: f32 = -58.0;
/// Little-endian f16, written by `tools/generate-denoiser.py`.
const WEIGHTS: &[u8; 2 * 2_134_384] = include_bytes!("../../../../assets/voice/deepfilternet3.f16");

/// Hands out the weights in the order the generator wrote them.
struct Reader(std::slice::Iter<'static, [u8; 2]>);
impl Reader {
	fn take(&mut self, count: usize) -> Box<[f32]> {
		self.0.by_ref().take(count).copied().map(f16).collect()
	}
}
fn f16(bytes: [u8; 2]) -> f32 {
	let bits = u16::from_le_bytes(bytes);
	let magnitude = u32::from(bits & 0x7fff);
	let value = if magnitude < 0x400 {
		magnitude as f32 / (1 << 24) as f32
	} else {
		f32::from_bits((magnitude << 13) + (112 << 23))
	};
	if bits >> 15 == 0 { value } else { -value }
}

/// `out += Σ input[c] * column c`, four columns at a time so each sum is stored once.
#[inline(always)]
fn add_columns(columns: &[f32], input: &[f32], out: &mut [f32]) {
	let height = out.len();
	let (inputs, last) = input.as_chunks::<4>();
	let (blocks, tail) = columns[..height * input.len()].split_at(height * inputs.len() * 4);
	for (block, x) in blocks.chunks_exact(4 * height).zip(inputs) {
		let (a, rest) = block.split_at(height);
		let (b, rest) = rest.split_at(height);
		let (c, d) = rest.split_at(height);
		for ((((out, a), b), c), d) in out.iter_mut().zip(a).zip(b).zip(c).zip(d) {
			*out += x[0] * a + x[1] * b + x[2] * c + x[3] * d;
		}
	}
	for (column, x) in tail.chunks_exact(height).zip(last) {
		for (out, value) in out.iter_mut().zip(column) {
			*out += x * value;
		}
	}
}
#[inline(always)]
fn relu(values: &mut [f32]) {
	for value in values {
		*value = value.max(0.0);
	}
}
/// Rational approximation, within 1e-6 of `f32::tanh`; the library call does not vectorize.
#[inline(always)]
fn tanh(x: f32) -> f32 {
	let x = x.clamp(-7.9, 7.9);
	let s = x * x;
	let p = -2.760_768_5e-16;
	let p = p * s + 2.000_188e-13;
	let p = p * s - 8.604_672e-11;
	let p = p * s + 5.122_297e-8;
	let p = p * s + 1.485_722_4e-5;
	let p = p * s + 6.372_619e-4;
	let p = p * s + 4.893_524_6e-3;
	let q = 1.198_258_4e-6;
	let q = q * s + 1.185_347_1e-4;
	let q = q * s + 2.268_434_6e-3;
	let q = q * s + 4.893_525e-3;
	x * p / q
}
#[inline(always)]
fn sigmoid(x: f32) -> f32 {
	0.5 * tanh(0.5 * x) + 0.5
}

/// Independent small matrices side by side.
struct Grouped {
	weights: Box<[f32]>,
	inputs: usize,
	outputs: usize,
}
impl Grouped {
	fn new(reader: &mut Reader, groups: usize, inputs: usize, outputs: usize) -> Self {
		Self {
			weights: reader.take(groups * inputs * outputs),
			inputs,
			outputs,
		}
	}
	#[inline(always)]
	fn run(&self, input: &[f32], out: &mut [f32]) {
		out.fill(0.0);
		for ((weights, input), out) in self
			.weights
			.chunks_exact(self.inputs * self.outputs)
			.zip(input.chunks_exact(self.inputs))
			.zip(out.chunks_exact_mut(self.outputs))
		{
			add_columns(weights, input, out);
		}
	}
}

struct Gru {
	input: Box<[f32]>,
	recurrent: Box<[f32]>,
	bias: Box<[f32]>,
}
impl Gru {
	fn new(reader: &mut Reader) -> Self {
		Self {
			input: reader.take(HIDDEN * 3 * HIDDEN),
			recurrent: reader.take(HIDDEN * 3 * HIDDEN),
			bias: reader.take(6 * HIDDEN),
		}
	}
	/// One step; `values` turns from the input into the new state. Gates come update, reset, new.
	#[inline(always)]
	fn run(&self, state: &mut [f32; HIDDEN], values: &mut [f32; HIDDEN]) {
		let mut input = [0.0; 3 * HIDDEN];
		let mut recurrent = [0.0; 3 * HIDDEN];
		input.copy_from_slice(&self.bias[..3 * HIDDEN]);
		recurrent.copy_from_slice(&self.bias[3 * HIDDEN..]);
		add_columns(&self.input, values, &mut input);
		add_columns(&self.recurrent, state, &mut recurrent);
		for i in 0..HIDDEN {
			let update = sigmoid(input[i] + recurrent[i]);
			let reset = sigmoid(input[HIDDEN + i] + recurrent[HIDDEN + i]);
			let new = tanh(input[2 * HIDDEN + i] + reset * recurrent[2 * HIDDEN + i]);
			state[i] = (1.0 - update) * new + update * state[i];
		}
		*values = *state;
	}
}

/// One small kernel per channel, then a full mix of the channels and a ReLU.
struct Separable {
	kernels: Box<[f32]>,
	mix: Box<[f32]>,
	bias: Box<[f32]>,
}
impl Separable {
	fn new(reader: &mut Reader, kernel: usize) -> Self {
		Self {
			kernels: reader.take(CHANNELS * kernel),
			mix: reader.take(CHANNELS * CHANNELS),
			bias: reader.take(CHANNELS),
		}
	}
	/// A kernel over three neighbouring bands, taking every `STRIDE`th band.
	#[inline(always)]
	fn down<const STRIDE: usize>(&self, input: &[f32], scratch: &mut [f32], out: &mut [f32]) {
		let bands = input.len() / CHANNELS;
		let mut padded = [0.0; LOW + 2];
		for ((kernel, input), row) in self
			.kernels
			.as_chunks::<3>()
			.0
			.iter()
			.zip(input.chunks_exact(bands))
			.zip(scratch.chunks_exact_mut(bands / STRIDE))
		{
			padded[1..=bands].copy_from_slice(input);
			padded[bands + 1] = 0.0;
			for (value, near) in row.iter_mut().zip(padded.windows(3).step_by(STRIDE)) {
				*value = kernel[0] * near[0] + kernel[1] * near[1] + kernel[2] * near[2];
			}
		}
		self.mix(&scratch[..CHANNELS * (bands / STRIDE)], out);
	}
	/// The transposed kernel: twice the bands.
	#[inline(always)]
	fn up(&self, input: &[f32], scratch: &mut [f32], out: &mut [f32]) {
		let bands = input.len() / CHANNELS;
		for ((kernel, input), row) in self
			.kernels
			.as_chunks::<3>()
			.0
			.iter()
			.zip(input.chunks_exact(bands))
			.zip(scratch.chunks_exact_mut(2 * bands))
		{
			for (i, value) in input.iter().enumerate() {
				let next = input.get(i + 1).copied().unwrap_or(0.0);
				row[2 * i] = kernel[1] * value;
				row[2 * i + 1] = kernel[2] * value + kernel[0] * next;
			}
		}
		self.mix(&scratch[..CHANNELS * 2 * bands], out);
	}
	#[inline(always)]
	fn mix(&self, input: &[f32], out: &mut [f32]) {
		mix(&self.mix, &self.bias, input, out);
	}
}
#[inline(always)]
fn mix(weights: &[f32], bias: &[f32], input: &[f32], out: &mut [f32]) {
	let channels = bias.len();
	let bands = out.len() / channels;
	for ((weights, bias), out) in weights
		.chunks_exact(weights.len() / channels)
		.zip(bias)
		.zip(out.chunks_exact_mut(bands))
	{
		out.fill(*bias);
		add_columns(input, weights, out);
	}
	relu(out);
}

/// The encoder's activations, scaled per channel and added back in the decoder.
struct Skip {
	scale: Box<[f32]>,
	bias: Box<[f32]>,
}
impl Skip {
	fn new(reader: &mut Reader) -> Self {
		Self {
			scale: reader.take(CHANNELS),
			bias: reader.take(CHANNELS),
		}
	}
	#[inline(always)]
	fn add(&self, input: &[f32], out: &mut [f32]) {
		let bands = input.len() / CHANNELS;
		for (((scale, bias), input), out) in self
			.scale
			.iter()
			.zip(&self.bias)
			.zip(input.chunks_exact(bands))
			.zip(out.chunks_exact_mut(bands))
		{
			for (out, input) in out.iter_mut().zip(input) {
				*out += (scale * input + bias).max(0.0);
			}
		}
	}
}

/// The last three frames of one input plane as the nine shifted rows a 3x3 kernel reads.
struct Recent<const BANDS: usize>([[f32; BANDS]; 9]);
impl<const BANDS: usize> Recent<BANDS> {
	#[inline(always)]
	fn push(&mut self, frame: &[f32; BANDS]) {
		self.0.copy_within(3.., 0);
		self.0[6][1..].copy_from_slice(&frame[..BANDS - 1]);
		self.0[7] = *frame;
		self.0[8][..BANDS - 1].copy_from_slice(&frame[1..]);
	}
}

struct Network {
	erb_first: (Box<[f32]>, Box<[f32]>),
	erb: [Separable; 3],
	low_first: Separable,
	low: Separable,
	low_embedding: Grouped,
	encoder_in: Grouped,
	encoder: Gru,
	encoder_out: Grouped,
	snr: (Box<[f32]>, f32),

	gains_in: Grouped,
	gains: [Gru; 2],
	gains_out: Grouped,
	stages: [(Skip, Separable); 3],
	gains_skip: Skip,
	gains_last: (Box<[f32]>, f32),

	filter_in: Grouped,
	filter: [Gru; 2],
	filter_skip: Grouped,
	filter_history: [Box<[f32]>; 3],
	filter_out: Grouped,
}

/// Everything the network carries from one frame to the next.
struct Memory {
	erb: Recent<ERB>,
	low: [Recent<LOW>; 2],
	/// First low-band activations of the last five frames, oldest first.
	low_frames: [[f32; CHANNELS * LOW]; ORDER],
	encoder: [f32; HIDDEN],
	gains: [[f32; HIDDEN]; 2],
	filter: [[f32; HIDDEN]; 2],
}

struct Output {
	/// The model's estimate for this frame, -15 (only noise) to 35 dB (clean).
	snr: f32,
	gains: [f32; ERB],
	/// `[bin][frame, oldest first][re, im]`
	filter: [f32; LOW * ORDER * 2],
}

impl Network {
	fn new() -> Self {
		let reader = &mut Reader(WEIGHTS.as_chunks::<2>().0.iter());
		let network = Self {
			erb_first: (reader.take(CHANNELS * 9), reader.take(CHANNELS)),
			erb: std::array::from_fn(|_| Separable::new(reader, 3)),
			low_first: Separable::new(reader, 9),
			low: Separable::new(reader, 3),
			low_embedding: Grouped::new(reader, 32, LOW, 16),
			encoder_in: Grouped::new(reader, 16, 32, 16),
			encoder: Gru::new(reader),
			encoder_out: Grouped::new(reader, 16, 16, 32),
			snr: (reader.take(EMBEDDING), reader.take(1)[0]),
			gains_in: Grouped::new(reader, 16, 32, 16),
			gains: std::array::from_fn(|_| Gru::new(reader)),
			gains_out: Grouped::new(reader, 16, 16, 32),
			stages: std::array::from_fn(|_| (Skip::new(reader), Separable::new(reader, 3))),
			gains_skip: Skip::new(reader),
			gains_last: (reader.take(CHANNELS * 3), reader.take(1)[0]),
			filter_in: Grouped::new(reader, 8, 64, 32),
			filter: std::array::from_fn(|_| Gru::new(reader)),
			filter_skip: Grouped::new(reader, 16, 32, 16),
			filter_history: [
				reader.take(2 * ORDER * ORDER * 32),
				reader.take(4 * ORDER * ORDER),
				reader.take(2 * ORDER),
			],
			filter_out: Grouped::new(reader, 16, 16, 60),
		};
		debug_assert!(reader.0.len() == 0);
		network
	}

	#[inline(always)]
	fn run(
		&self,
		memory: &mut Memory,
		erb: &[f32; ERB],
		low: &[[f32; LOW]; 2],
		output: &mut Output,
	) {
		let mut scratch = [0.0; CHANNELS * LOW];
		// Encoder: the band levels of three frames, down to eight bands.
		memory.erb.push(erb);
		let mut e0 = [0.0; CHANNELS * ERB];
		mix(
			&self.erb_first.0,
			&self.erb_first.1,
			memory.erb.0.as_flattened(),
			&mut e0,
		);
		let (mut e1, mut e2, mut e3) = (
			[0.0; CHANNELS * 16],
			[0.0; CHANNELS * 8],
			[0.0; CHANNELS * 8],
		);
		self.erb[0].down::<2>(&e0, &mut scratch, &mut e1);
		self.erb[1].down::<2>(&e1, &mut scratch, &mut e2);
		self.erb[2].down::<1>(&e2, &mut scratch, &mut e3);
		// The low bins' real and imaginary parts, each through half of the channels.
		for (recent, low) in memory.low.iter_mut().zip(low) {
			recent.push(low);
		}
		for (channel, (kernel, row)) in self
			.low_first
			.kernels
			.as_chunks::<9>()
			.0
			.iter()
			.zip(scratch.as_chunks_mut::<LOW>().0)
			.enumerate()
		{
			row.fill(0.0);
			let plane = &memory.low[channel / (CHANNELS / 2)];
			add_columns(plane.0.as_flattened(), kernel, row);
		}
		memory.low_frames.copy_within(1.., 0);
		self.low_first
			.mix(&scratch, &mut memory.low_frames[ORDER - 1]);
		let mut c1 = [0.0; CHANNELS * LOW / 2];
		self.low
			.down::<2>(&memory.low_frames[ORDER - 1], &mut scratch, &mut c1);
		// Both meet in one embedding, band by band.
		let mut by_band = [0.0; CHANNELS * LOW / 2];
		transpose(&c1, &mut by_band);
		let mut combined = [0.0; EMBEDDING];
		self.low_embedding.run(&by_band, &mut combined);
		relu(&mut combined);
		let mut by_band = [0.0; EMBEDDING];
		transpose(&e3, &mut by_band);
		for (value, band) in combined.iter_mut().zip(by_band) {
			*value += band;
		}
		let mut hidden = [0.0; HIDDEN];
		self.encoder_in.run(&combined, &mut hidden);
		relu(&mut hidden);
		self.encoder.run(&mut memory.encoder, &mut hidden);
		let mut embedding = [0.0; EMBEDDING];
		self.encoder_out.run(&hidden, &mut embedding);
		relu(&mut embedding);
		let snr: f32 = embedding.iter().zip(&self.snr.0).map(|(x, w)| x * w).sum();
		output.snr = 50.0 * sigmoid(snr + self.snr.1) - 15.0;

		// A gain for each band, back up from eight bands to thirty-two.
		self.gains_in.run(&embedding, &mut hidden);
		relu(&mut hidden);
		for (gru, state) in self.gains.iter().zip(&mut memory.gains) {
			gru.run(state, &mut hidden);
		}
		self.gains_out.run(&hidden, &mut combined);
		relu(&mut combined);
		let mut d3 = [0.0; CHANNELS * 8];
		for (channel, row) in d3.as_chunks_mut::<8>().0.iter_mut().enumerate() {
			for (band, value) in row.iter_mut().enumerate() {
				*value = combined[band * CHANNELS + channel];
			}
		}
		let [(skip3, up3), (skip2, up2), (skip1, up1)] = &self.stages;
		let (mut d2, mut d1, mut d0) = (
			[0.0; CHANNELS * 8],
			[0.0; CHANNELS * 16],
			[0.0; CHANNELS * ERB],
		);
		skip3.add(&e3, &mut d3);
		up3.down::<1>(&d3, &mut scratch, &mut d2);
		skip2.add(&e2, &mut d2);
		up2.up(&d2, &mut scratch, &mut d1);
		skip1.add(&e1, &mut d1);
		up1.up(&d1, &mut scratch, &mut d0);
		self.gains_skip.add(&e0, &mut d0);
		output.gains.fill(self.gains_last.1);
		for (kernel, row) in self
			.gains_last
			.0
			.as_chunks::<3>()
			.0
			.iter()
			.zip(d0.as_chunks::<ERB>().0)
		{
			let mut shifted = Recent([[0.0; ERB]; 9]);
			shifted.push(row);
			add_columns(shifted.0[6..].as_flattened(), kernel, &mut output.gains);
		}
		for gain in &mut output.gains {
			*gain = sigmoid(*gain);
		}

		// Five complex taps for each low bin.
		self.filter_in.run(&embedding, &mut hidden);
		relu(&mut hidden);
		for (gru, state) in self.filter.iter().zip(&mut memory.filter) {
			gru.run(state, &mut hidden);
		}
		let mut skipped = [0.0; HIDDEN];
		self.filter_skip.run(&embedding, &mut skipped);
		for (value, skipped) in hidden.iter_mut().zip(skipped) {
			*value += skipped;
		}
		self.filter_out.run(&hidden, &mut output.filter);
		let [kernels, weights, bias] = &self.filter_history;
		let mut taps = [0.0; 2 * ORDER * LOW];
		let rows = scratch.as_chunks_mut::<LOW>().0;
		for (index, (kernel, row)) in kernels
			.as_chunks::<{ ORDER * CHANNELS / 2 }>()
			.0
			.iter()
			.zip(rows)
			.enumerate()
		{
			row.fill(0.0);
			let half = index / ORDER * (CHANNELS / 2 * LOW);
			for (kernel, frame) in kernel
				.as_chunks::<{ CHANNELS / 2 }>()
				.0
				.iter()
				.zip(memory.low_frames.iter())
			{
				add_columns(&frame[half..], kernel, row);
			}
		}
		mix(weights, bias, &scratch[..2 * ORDER * LOW], &mut taps);
		for (bin, row) in output
			.filter
			.as_chunks_mut::<{ 2 * ORDER }>()
			.0
			.iter_mut()
			.enumerate()
		{
			for (tap, value) in row.iter_mut().enumerate() {
				*value = tanh(*value) + taps[tap * LOW + bin];
			}
		}
	}

	#[cfg(target_arch = "x86_64")]
	#[target_feature(enable = "avx2")]
	fn run_avx2(
		&self,
		memory: &mut Memory,
		erb: &[f32; ERB],
		low: &[[f32; LOW]; 2],
		output: &mut Output,
	) {
		self.run(memory, erb, low, output);
	}
}
/// `[channel][band]` to `[band][channel]`.
#[inline(always)]
fn transpose(input: &[f32], out: &mut [f32]) {
	let bands = input.len() / CHANNELS;
	for (channel, row) in input.chunks_exact(bands).enumerate() {
		for (band, value) in row.iter().enumerate() {
			out[band * CHANNELS + channel] = *value;
		}
	}
}

/// The signal path's history, and the network's.
struct State {
	previous: [f32; HOP],
	overlap: [f32; HOP],
	level_mean: [f32; ERB],
	low_mean: [f32; LOW],
	/// How loud the microphone's loud moments are, in dBFS: up within a second, so one bang
	/// barely counts, and down by a decibel a second.
	loudness: f32,
	/// Spectra of the last five frames, oldest first; the middle one is the frame put out.
	spectra: [[Complex32; BINS]; ORDER],
	memory: Memory,
}
impl State {
	fn new() -> Self {
		Self {
			previous: [0.0; HOP],
			overlap: [0.0; HOP],
			level_mean: std::array::from_fn(|i| -60.0 - 30.0 * i as f32 / (ERB - 1) as f32),
			low_mean: std::array::from_fn(|i| 1e-3 - 9e-4 * i as f32 / (LOW - 1) as f32),
			loudness: QUIETEST,
			spectra: [[Complex32::default(); BINS]; ORDER],
			memory: Memory {
				erb: Recent([[0.0; ERB]; 9]),
				low: [const { Recent([[0.0; LOW]; 9]) }; 2],
				low_frames: [[0.0; CHANNELS * LOW]; ORDER],
				encoder: [0.0; HIDDEN],
				gains: [[0.0; HIDDEN]; 2],
				filter: [[0.0; HIDDEN]; 2],
			},
		}
	}
}

pub struct DeepFilter {
	network: Network,
	state: Box<State>,
	output: Box<Output>,
	forward: Arc<dyn RealToComplex<f32>>,
	inverse: Arc<dyn ComplexToReal<f32>>,
	fft_scratch: Vec<Complex32>,
	window: [f32; 2 * HOP],
	/// Bins of each ERB band.
	bands: [usize; ERB],
}
impl DeepFilter {
	/// Unpacks the weights (a few milliseconds and 8.5 MB); never call it on an audio path.
	pub fn new() -> Self {
		let mut planner = RealFftPlanner::new();
		let forward = planner.plan_fft_forward(2 * HOP);
		let inverse = planner.plan_fft_inverse(2 * HOP);
		let scratch = forward.get_scratch_len().max(inverse.get_scratch_len());
		Self {
			network: Network::new(),
			state: Box::new(State::new()),
			output: Box::new(Output {
				snr: 0.0,
				gains: [0.0; ERB],
				filter: [0.0; LOW * ORDER * 2],
			}),
			forward,
			inverse,
			fft_scratch: vec![Complex32::default(); scratch],
			// Vorbis power-complementary window.
			window: std::array::from_fn(|i| {
				let half = std::f64::consts::FRAC_PI_2;
				let sine = (half * (i as f64 + 0.5) / HOP as f64).sin();
				(half * sine * sine).sin() as f32
			}),
			bands: bands(),
		}
	}
	/// Forgets everything heard so far.
	pub fn reset(&mut self) {
		*self.state = State::new();
	}

	/// Cleans one hop in place, `DELAY` samples late. `floor` is the least of the original that
	/// stays, as a factor: 0 removes all the noise it can, 1 is the input, only delayed.
	/// Returns the model's estimate of speech over noise, -15 to 35 dB.
	pub fn process(&mut self, hop: &mut [f32; HOP], floor: f32) -> f32 {
		let state = &mut *self.state;
		let mut buffer = [0.0; 2 * HOP];
		buffer[..HOP].copy_from_slice(&state.previous);
		buffer[HOP..].copy_from_slice(hop);
		state.previous = *hop;
		let power = hop.iter().map(|sample| sample * sample).sum::<f32>() / HOP as f32;
		let above = 10.0 * (power + 1e-12).log10() - state.loudness;
		state.loudness += if above > 0.0 { 0.02 * above } else { -0.01 };
		state.loudness = state.loudness.max(QUIETEST);
		let boost = 10.0_f32.powf((SHOWN - state.loudness) / 20.0);
		for (sample, window) in buffer.iter_mut().zip(&self.window) {
			*sample *= window;
		}
		state.spectra.copy_within(1.., 0);
		let newest = &mut state.spectra[ORDER - 1];
		// The buffer sizes are the planned ones, so neither transform can fail.
		let _ = self
			.forward
			.process_with_scratch(&mut buffer, newest, &mut self.fft_scratch);
		for bin in newest.iter_mut() {
			*bin *= 1.0 / (2 * HOP) as f32;
		}

		let mut erb = [0.0; ERB];
		let mut start = 0;
		for ((level, mean), width) in erb.iter_mut().zip(&mut state.level_mean).zip(self.bands) {
			let power: f32 = newest[start..start + width]
				.iter()
				.map(|bin| bin.norm_sqr())
				.sum();
			start += width;
			let db = 10.0 * (boost * boost * power / width as f32 + 1e-10).log10();
			*mean = db * (1.0 - NORM) + *mean * NORM;
			*level = (db - *mean) / 40.0;
		}
		let mut low = [[0.0; LOW]; 2];
		for (i, (bin, mean)) in newest.iter().zip(&mut state.low_mean).enumerate() {
			// The floor keeps minutes of digital silence from dividing by zero.
			*mean = (boost * bin.norm() * (1.0 - NORM) + *mean * NORM).max(1e-12);
			let scale = boost / mean.sqrt();
			low[0][i] = bin.re * scale;
			low[1][i] = bin.im * scale;
		}
		infer(
			&self.network,
			&mut state.memory,
			&erb,
			&low,
			&mut self.output,
		);

		let output = &self.output;
		let mut clean = state.spectra[ORDER / 2];
		let mut start = 0;
		for (gain, width) in output.gains.iter().zip(self.bands) {
			for bin in &mut clean[start..start + width] {
				*bin *= *gain;
			}
			start += width;
		}
		for (index, (bin, taps)) in clean
			.iter_mut()
			.zip(output.filter.as_chunks::<{ 2 * ORDER }>().0)
			.enumerate()
		{
			*bin = state
				.spectra
				.iter()
				.zip(taps.as_chunks::<2>().0)
				.map(|(frame, tap)| frame[index] * Complex32::new(tap[0], tap[1]))
				.sum();
		}
		for (bin, original) in clean.iter_mut().zip(&state.spectra[ORDER / 2]) {
			*bin = *bin * (1.0 - floor) + original * floor;
		}
		// A real signal has none here; the inverse transform refuses anything else.
		clean[0].im = 0.0;
		clean[BINS - 1].im = 0.0;
		let _ = self
			.inverse
			.process_with_scratch(&mut clean, &mut buffer, &mut self.fft_scratch);
		for i in 0..HOP {
			hop[i] = buffer[i] * self.window[i] + state.overlap[i];
			state.overlap[i] = buffer[HOP + i] * self.window[HOP + i];
		}
		output.snr
	}
}

#[allow(unsafe_code)]
fn infer(
	network: &Network,
	memory: &mut Memory,
	erb: &[f32; ERB],
	low: &[[f32; LOW]; 2],
	output: &mut Output,
) {
	#[cfg(target_arch = "x86_64")]
	if std::arch::is_x86_feature_detected!("avx2") {
		// SAFETY: the processor has AVX2, the only thing the function needs.
		unsafe { network.run_avx2(memory, erb, low, output) };
		return;
	}
	network.run(memory, erb, low, output);
}

/// Bins per ERB band: equal steps on the ERB scale, at least two bins each.
fn bands() -> [usize; ERB] {
	let top = 9.265 * (24_000.0_f32 / (24.7 * 9.265)).ln_1p();
	let (mut previous, mut borrowed) = (0, 0);
	let mut bands = std::array::from_fn(|i| {
		let erb = (i + 1) as f32 * top / ERB as f32;
		let edge = (24.7 * 9.265 * ((erb / 9.265).exp() - 1.0) / 50.0).round() as i32;
		let width = edge - previous - borrowed;
		previous = edge;
		borrowed = (2 - width).max(0);
		width.max(2) as usize
	});
	bands[ERB - 1] = BINS - bands[..ERB - 1].iter().sum::<usize>();
	bands
}

#[cfg(test)]
pub mod tests {
	use super::*;

	/// A synthetic voice: a gliding pitch with three formants, four syllables a second, silent
	/// in every even second. Peaks near -21 dBFS.
	pub fn voice(samples: usize) -> Vec<f32> {
		use std::f64::consts::{PI, TAU};
		let harmonics: Vec<(f64, f64)> = (1..30)
			.map(|h| {
				let bump = |center: f64, width: f64| {
					(-((130.0 * f64::from(h) - center) / width).powi(2)).exp()
				};
				let weight =
					bump(600.0, 250.0) + 0.6 * bump(1300.0, 300.0) + 0.3 * bump(2600.0, 400.0);
				(f64::from(h), weight)
			})
			.collect();
		(0..samples)
			.map(|i| {
				let t = i as f64 / 48_000.0;
				if t % 2.0 < 1.0 {
					return 0.0;
				}
				let phase = TAU * (130.0 * t - 3.0 * (TAU * 2.5 * t).cos());
				let sound: f64 = harmonics.iter().map(|(h, w)| w * (h * phase).sin()).sum();
				(0.05 * sound * (PI * (t * 4.0 % 1.0)).sin().powi(2)) as f32
			})
			.collect()
	}
	pub fn hiss(samples: usize) -> impl Iterator<Item = f32> {
		let mut seed = 17_u32;
		std::iter::repeat_with(move || {
			seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
			seed as i32 as f32 / i32::MAX as f32
		})
		.take(samples)
	}
	pub fn db(samples: &[f32]) -> f32 {
		let power: f32 = samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32;
		10.0 * (power + 1e-14).log10()
	}

	/// Expected values: the published ONNX graphs in ONNX Runtime over the same signal, with
	/// libDF's signal path in double precision. Pins the weights, their order and every layer.
	#[test]
	fn matches_the_published_network() {
		let mut audio: Vec<f32> = voice(4 * 48_000)
			.into_iter()
			.zip(hiss(4 * 48_000))
			.map(|(voice, hiss)| 0.3 * voice + 0.003 * hiss)
			.collect();
		let mut model = DeepFilter::new();
		let snr: Vec<f32> = audio
			.as_chunks_mut::<HOP>()
			.0
			.iter_mut()
			.map(|hop| model.process(hop, 0.0))
			.collect();
		for (hop, level, expected) in [
			(110, -37.21, 13.51),
			(140, -33.22, 16.78),
			(160, -38.21, 17.42),
			(190, -33.39, 19.75),
			(230, -99.27, -14.95),
			(310, -36.94, 11.47),
			(333, -43.17, 12.08),
			(350, -56.43, -3.96),
			(390, -33.28, 15.15),
		] {
			let actual = db(&audio[hop * HOP..(hop + 1) * HOP]);
			assert!((actual - level).abs() < 0.5, "hop {hop}: {actual} dB");
			assert!((snr[hop] - expected).abs() < 0.3, "hop {hop}: {}", snr[hop]);
		}
	}

	#[test]
	fn no_reduction_only_delays_and_a_reset_forgets() {
		let input: Vec<f32> = hiss(100 * HOP).map(|sample| 0.2 * sample).collect();
		let mut model = DeepFilter::new();
		let mut run = |floor: f32| {
			model.reset();
			let mut audio = input.clone();
			for hop in audio.as_chunks_mut::<HOP>().0 {
				model.process(hop, floor);
			}
			audio
		};
		let delayed = run(1.0);
		assert!(delayed[..DELAY - HOP].iter().all(|sample| *sample == 0.0));
		for (output, input) in delayed[DELAY..].iter().zip(&input) {
			assert!((output - input).abs() < 1e-5);
		}
		assert_eq!(run(0.0), run(0.0));
	}

	#[test]
	fn digital_silence_and_full_scale_stay_finite() {
		let mut model = DeepFilter::new();
		for value in [0.0, 1.0, 0.0] {
			for _ in 0..200 {
				let mut hop = [value; HOP];
				assert!(model.process(&mut hop, 0.0).is_finite());
				assert!(hop.iter().all(|sample| sample.is_finite()));
			}
		}
	}

	#[test]
	fn tanh_is_close() {
		for i in -2000..=2000 {
			let x = i as f32 / 200.0;
			assert!((tanh(x) - x.tanh()).abs() < 2e-6, "{x}");
		}
	}
}
