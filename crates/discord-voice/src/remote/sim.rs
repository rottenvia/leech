//! The picture over a simulated network on a clock of its own: the host's real rate control,
//! pacing and resends against the viewer's real reassembly.
use super::host::{Recent, Steady, due, piece};
use super::viewer::Reassembly;
use super::wire;
use crate::screen::EncodedFrame;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Steps of the clock per millisecond, and one picture every so many: a hundred a second.
const STEPS: u64 = 4;
const PICTURE: u64 = 10 * STEPS;
const START: u32 = 8_000_000;
static ZEROS: [u8; wire::MAX_FRAGMENT] = [0; wire::MAX_FRAGMENT];
/// 1080p at 120 a second.
const MAXIMUM: u32 = 27_371_520;

#[derive(Clone, Copy)]
struct Net {
	/// Round trip in milliseconds.
	trip: u64,
	/// Megabits a second it takes, and the milliseconds of that it takes at once before it drops.
	limit: f64,
	slack: f64,
	/// What is above the limit queues for that long, instead of passing until the slack is used up.
	queues: bool,
	/// Lost whatever the rate.
	noise: f64,
	/// Nothing passes for so many milliseconds every five seconds.
	gap: u64,
	/// This part arrives up to 3 ms late, after what was sent behind it.
	late: f64,
}
const NET: Net = Net {
	trip: 16,
	limit: 200.0,
	slack: 10.0,
	queues: false,
	noise: 0.0,
	gap: 0,
	late: 0.0,
};

#[derive(Debug, Default)]
struct Watched {
	/// Per minute.
	keyframes: f64,
	/// Milliseconds a minute in which a picture was overdue.
	frozen: f64,
	/// The bitrate's average after the first ten seconds, in Mbps.
	mbps: f64,
	/// From capture to whole, in milliseconds: the middle one, and 99 of 100.
	delay: [u64; 2],
	resent: u32,
	given_up: u32,
	/// Datagrams lost on the way, per cent.
	lost: f64,
}

struct Random(u64);
impl Random {
	fn next(&mut self) -> f64 {
		self.0 ^= self.0 << 13;
		self.0 ^= self.0 >> 7;
		self.0 ^= self.0 << 17;
		(self.0 >> 11) as f64 / (1u64 << 53) as f64
	}
}

/// A direction of the network.
struct Way {
	net: Net,
	random: Random,
	backlog: f64,
	at: u64,
	counter: u64,
	bytes: u64,
	coming: BTreeMap<(u64, u64), (u8, Vec<u8>)>,
}
impl Way {
	fn new(net: Net, seed: u64) -> Self {
		Self {
			net,
			random: Random(seed),
			backlog: 0.0,
			at: 0,
			counter: 0,
			bytes: 0,
			coming: BTreeMap::new(),
		}
	}
	/// Milliseconds of queue.
	fn queue(&mut self, now: u64) -> f64 {
		let bits = self.net.limit * 1000.0;
		self.backlog = (self.backlog - (now - self.at) as f64 / STEPS as f64 * bits).max(0.0);
		self.at = now;
		self.backlog / bits
	}
	fn send(&mut self, now: u64, kind: u8, payload: Vec<u8>) {
		self.counter += 1;
		self.bytes += payload.len() as u64 + 36;
		let queue = self.queue(now);
		let gap = self.net.gap * STEPS;
		if queue > self.net.slack
			|| now % (5000 * STEPS) >= 5000 * STEPS - gap
			|| self.random.next() < self.net.noise
		{
			return;
		}
		self.backlog += (payload.len() + 64) as f64 * 8.0;
		let mut delay = self.net.trip as f64 / 2.0;
		if self.net.queues {
			delay += queue;
		}
		if self.random.next() < self.net.late {
			delay += self.random.next() * 3.0;
		}
		let arrival = now + (delay * STEPS as f64) as u64;
		self.coming.insert((arrival, self.counter), (kind, payload));
	}
	fn arrived(&mut self, now: u64) -> Option<(u64, u8, Vec<u8>)> {
		let (&(at, counter), _) = self.coming.first_key_value()?;
		let (kind, payload) = (at <= now).then(|| self.coming.pop_first())??.1;
		Some((counter, kind, payload))
	}
}

/// Datagrams of one picture on their way out.
struct Leaving {
	began: Option<u64>,
	total: usize,
	sent: usize,
	datagrams: VecDeque<(u8, Vec<u8>)>,
}
impl Leaving {
	fn new(datagrams: VecDeque<(u8, Vec<u8>)>) -> Self {
		Self {
			began: None,
			total: datagrams.len(),
			sent: 0,
			datagrams,
		}
	}
	/// Sends what is due, and says whether that was all.
	fn go(&mut self, now: u64, down: &mut Way) -> bool {
		let since = now - *self.began.get_or_insert(now);
		if since.is_multiple_of(STEPS) {
			let due = due(self.total, Duration::from_millis(since / STEPS));
			while self.sent < due
				&& let Some((kind, payload)) = self.datagrams.pop_front()
			{
				down.send(now, kind, payload);
				self.sent += 1;
			}
		}
		self.datagrams.is_empty()
	}
}

fn written(fragment: wire::Fragment) -> Vec<u8> {
	let mut out = [0; wire::MAX_PAYLOAD];
	let len = fragment.write(&mut out);
	out[..len].to_vec()
}

fn watch(net: Net, seconds: u64) -> Watched {
	let start = Instant::now();
	let clock = |step: u64| start + Duration::from_micros(step * 1000 / STEPS);
	let (mut down, mut up) = (Way::new(net, 0x9e37), Way::new(net, 0x79b9));
	let mut random = Random(0x1234_5678);
	// The host.
	let mut rate = Steady::new(START);
	let mut recent = Recent::default();
	let (mut bitrate, mut trips) = (START, [0u32; 2]);
	let (mut keyframe, mut honoured, mut debt) = (true, 0, 0.0);
	let mut pictures = VecDeque::<Leaving>::new();
	let mut again = Vec::<Leaving>::new();
	let mut id = 0u32;
	// The viewer.
	let mut frames = Reassembly::default();
	let (mut highest, mut received, mut sampled) = (0u64, 0u64, (0u64, 0u64));
	let (mut asked, mut shown) = (0u64, 0u64);
	let (mut keyframes, mut frozen, mut sum) = (0u32, 0u64, 0.0);
	let (mut captured, mut delays, mut next) = (Vec::new(), Vec::new(), 1u32);
	let steps = seconds * 1000 * STEPS;
	for step in 0..steps {
		let now = clock(step);
		while let Some((_, kind, payload)) = up.arrived(step) {
			match kind {
				wire::KEYFRAME if step - honoured >= 200 * STEPS => {
					(honoured, keyframe) = (step, true);
				}
				wire::LOSS => {
					let permille = wire::Reader(&payload).u16().unwrap();
					bitrate = rate.report(permille, trips, down.bytes, MAXIMUM, now);
				}
				wire::RESEND => {
					if let Some((id, frame, pieces)) = recent.again(&payload, bitrate, now) {
						let sent = |index| written(piece(id, &frame, usize::from(index)));
						again.push(Leaving::new(
							pieces
								.into_iter()
								.map(|at| (wire::VIDEO, sent(at)))
								.collect(),
						));
					}
				}
				_ => {}
			}
		}
		if step.is_multiple_of(200 * STEPS) {
			let queue = if net.queues { down.queue(step) } else { 0.0 };
			trips = [net.trip as u32 + queue as u32, trips[0]];
		}
		if step.is_multiple_of(PICTURE) && pictures.len() < 5 {
			// A keyframe is several pictures' worth, which the ones after it save up again.
			let usual = f64::from(bitrate) / 800.0 * (0.7 + 0.6 * random.next());
			let size = if keyframe {
				debt = usual * 3.0;
				usual * 4.0
			} else {
				let saved = debt.min(usual * 0.3);
				debt -= saved;
				usual - saved
			};
			id += 1;
			captured.push(step);
			let frame = Arc::new(EncodedFrame {
				data: vec![0; size as usize],
				timestamp: step as u32,
				keyframe,
			});
			recent.keep(id, frame.clone());
			let count = frame.data.len().div_ceil(wire::MAX_FRAGMENT);
			let last = frame.data.len() - (count - 1) * wire::MAX_FRAGMENT;
			let repairs = (0..wire::repairs(count)).map(|index| wire::Fragment {
				index: index as u16,
				timestamp: last as u32,
				data: &ZEROS[..if count == 1 { last } else { ZEROS.len() }],
				..piece(id, &frame, 0)
			});
			let datagrams = (0..count)
				.map(|index| (wire::VIDEO, written(piece(id, &frame, index))))
				.chain(repairs.map(|repair| (wire::REPAIR, written(repair))))
				.collect();
			pictures.push_back(Leaving::new(datagrams));
			keyframe = false;
		}
		if pictures
			.front_mut()
			.is_some_and(|first| first.go(step, &mut down))
		{
			pictures.pop_front();
		}
		again.retain_mut(|picture| !picture.go(step, &mut down));

		while let Some((counter, kind, payload)) = down.arrived(step) {
			(highest, received) = (highest.max(counter), received + 1);
			if kind == wire::VIDEO {
				frames.push(&wire::Fragment::read(&payload).unwrap(), now);
			} else {
				frames.repair(&wire::Fragment::read_repair(&payload).unwrap(), now);
			}
		}
		while let Some((data, key)) = frames.next() {
			// In order, each once, and nothing left out without a keyframe.
			let at = frames.last();
			assert!(at == next || (key && at > next), "{at} after {next}");
			assert!(!data.is_empty());
			next = at + 1;
			delays.push(step - captured[at as usize - 1]);
			let gap = step - shown;
			if gap > PICTURE * 5 / 2 {
				frozen += gap - PICTURE;
			}
			shown = step;
		}
		for request in frames.chase(now, Duration::from_millis(net.trip)) {
			up.send(step, wire::RESEND, request);
		}
		if frames.wants_keyframe() && step - asked >= 300 * STEPS {
			asked = step;
			keyframes += 1;
			up.send(step, wire::KEYFRAME, Vec::new());
		}
		if step.is_multiple_of(500 * STEPS) && highest - sampled.0 >= 20 {
			let expected = highest - sampled.0;
			let missing = expected.saturating_sub(received - sampled.1);
			let permille = (missing * 1000 / expected) as u16;
			up.send(step, wire::LOSS, permille.to_le_bytes().to_vec());
			sampled = (highest, received);
		}
		if step >= 10_000 * STEPS {
			sum += f64::from(bitrate);
		}
	}
	frozen += (steps - shown).saturating_sub(PICTURE * 5 / 2);
	delays.sort_unstable();
	let minutes = seconds as f64 / 60.0;
	Watched {
		keyframes: f64::from(keyframes) / minutes,
		frozen: frozen as f64 / STEPS as f64 / minutes,
		mbps: sum / (steps - 10_000 * STEPS) as f64 / 1e6,
		delay: [50, 99].map(|part| delays[(delays.len() - 1) * part / 100] / STEPS),
		resent: frames.resent,
		given_up: frames.given_up,
		lost: 100.0 - received as f64 / highest as f64 * 100.0,
	}
}

/// The networks worth looking at, by name.
fn networks(trip: u64) -> [(&'static str, Net); 9] {
	let net = Net { trip, ..NET };
	[
		("clean", net),
		("drops above 15 Mbps", Net { limit: 15.0, ..net }),
		("drops above 5 Mbps", Net { limit: 5.0, ..net }),
		(
			"queues 100 ms above 15 Mbps",
			Net {
				limit: 15.0,
				slack: 100.0,
				queues: true,
				..net
			},
		),
		("1% lost", Net { noise: 0.01, ..net }),
		("2% lost", Net { noise: 0.02, ..net }),
		("15 ms gap every 5 s", Net { gap: 15, ..net }),
		("5% up to 3 ms late", Net { late: 0.05, ..net }),
		(
			"15 Mbps, 1% lost, 2% late",
			Net {
				limit: 15.0,
				noise: 0.01,
				late: 0.02,
				..net
			},
		),
	]
}

/// `cargo test -p discord-voice remote::sim -- --ignored --nocapture` prints the table.
#[test]
#[ignore = "prints two minutes on each network"]
fn table() {
	for trip in [16, 60] {
		for (name, net) in networks(trip) {
			let Watched {
				keyframes,
				frozen,
				mbps,
				delay,
				resent,
				given_up,
				lost,
			} = watch(net, 120);
			eprintln!(
				"{trip} ms, {name}: {keyframes:.1} keyframes/min, frozen {frozen:.0} ms/min, {mbps:.1} Mbps, delay {}/{} ms, {resent} resent, {given_up} given up, lost {lost:.2}%",
				delay[0], delay[1]
			);
		}
	}
}
