//! Whether someone who watches a stream really sees it, told through the call's own encrypted
//! audio. An Opus packet may carry padding that every decoder skips (RFC 6716, 3.2.5), so a few
//! bytes there reach the other Leech users of the call and nobody else notices. The bytes are
//! framed as an Opus extension with an experimental number, which decoders that read the padding
//! must skip too. They carry no sound and no speaking state.
use std::time::Duration;
use tokio::time::Instant;

/// Extension 120 up to the end of the padding, "Lee", version 1, kind 1 (a stream's viewer).
const MARK: [u8; 6] = [120 << 1, b'L', b'e', b'e', 1, 1];
/// The mark, its flags and one spare byte.
const LENGTH: usize = MARK.len() + 2;
const AWAY: u8 = 1;
/// The largest packet receivers take.
const MAX_OPUS: usize = 1275;
/// Said this often in a row on each change, so one lost packet does not matter.
const REPEAT: u8 = 3;
/// And again while watching, for those who came later or lost all of them.
const EVERY: Duration = Duration::from_secs(2);
/// Unheard for this long, nothing is known about someone any more.
const FORGET: Duration = Duration::from_millis(6500);

/// `opus` with the state in its padding. A packet of several frames, or one with no room left,
/// comes back as it is: the next one will do.
pub(crate) fn mark(opus: &[u8], away: bool) -> Vec<u8> {
	let mut packet = opus.to_vec();
	// Code 0, one frame, becomes code 3 with one frame of the same size and padding after it.
	if opus.len() < 2 || opus[0] & 3 != 0 || opus.len() + 2 + LENGTH > MAX_OPUS {
		return packet;
	}
	packet[0] |= 3;
	packet.splice(1..1, [0x41, LENGTH as u8]);
	packet.extend(MARK);
	packet.extend([if away { AWAY } else { 0 }, 0]);
	packet
}

/// The packet without a mark, and what the mark said. Anything else comes back untouched.
pub(crate) fn read(mut opus: Vec<u8>) -> (Vec<u8>, Option<bool>) {
	let &[toc, 0x41, padding, ..] = opus.as_slice() else {
		return (opus, None);
	};
	let padding = usize::from(padding);
	if toc & 3 != 3 || !(LENGTH..255).contains(&padding) || opus.len() <= 3 + padding {
		return (opus, None);
	}
	let at = opus.len() - padding;
	if opus[at..at + MARK.len()] != MARK {
		return (opus, None);
	}
	let away = opus[at + MARK.len()] & AWAY != 0;
	opus.truncate(at);
	opus.drain(1..3);
	opus[0] &= !3;
	(opus, Some(away))
}

/// When this device says whether it sees the stream it watches.
#[derive(Default)]
pub(crate) struct Teller {
	told: Option<bool>,
	left: u8,
	again: Option<Instant>,
}

impl Teller {
	/// Called for every 20 ms packet that could go out: what this one has to say, if anything.
	/// `away` is `None` while no stream is watched.
	pub fn next(&mut self, away: Option<bool>, now: Instant) -> Option<bool> {
		let Some(state) = away else {
			*self = Self::default();
			return None;
		};
		if self.told != away {
			self.told = away;
			self.left = REPEAT;
		}
		if self.left == 0 && self.again.is_some_and(|at| now < at) {
			return None;
		}
		self.left = self.left.saturating_sub(1);
		self.again = Some(now + EVERY);
		Some(state)
	}
}

/// What the others in the call said last. Whoever is not in it counts as looking.
#[derive(Default)]
pub(crate) struct Heard(Vec<(u64, bool, Instant)>);

impl Heard {
	/// Takes in what `user` said; true when that changes who is away.
	pub fn hear(&mut self, user: u64, away: bool, now: Instant) -> bool {
		if let Some(entry) = self.0.iter_mut().find(|entry| entry.0 == user) {
			let changed = entry.1 != away;
			*entry = (user, away, now);
			return changed;
		}
		// Only members of the call get here, so the call's own limit bounds the list.
		self.0.push((user, away, now));
		away
	}
	/// Forgets `user`, and everyone unheard for a while; true when that changes who is away.
	pub fn forget(&mut self, user: Option<u64>, now: Instant) -> bool {
		let mut changed = false;
		self.0.retain(|(who, away, at)| {
			let keep = Some(*who) != user && now.duration_since(*at) < FORGET;
			changed |= !keep && *away;
			keep
		});
		changed
	}
	pub fn away(&self) -> Vec<u64> {
		let away = self.0.iter().filter(|(_, away, _)| *away);
		away.map(|(user, _, _)| *user).collect()
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use opus2::{Application, Channels, Decoder, Encoder};

	#[test]
	fn a_marked_packet_decodes_to_the_same_sound_and_reads_back() {
		let mut encoder = Encoder::new(48_000, Channels::Mono, Application::Voip).unwrap();
		encoder.set_inband_fec(true).unwrap();
		encoder.set_packet_loss_perc(10).unwrap();
		let mut plain = Decoder::new(48_000, Channels::Mono).unwrap();
		let mut padded = Decoder::new(48_000, Channels::Mono).unwrap();
		let (mut a, mut b) = ([0.0f32; 5760], [0.0f32; 5760]);
		for index in 0..50 {
			let mut packet = if index % 10 == 9 {
				davey::OPUS_SILENCE_PACKET.to_vec()
			} else {
				let pcm: [f32; 960] =
					std::array::from_fn(|i| ((index * 960 + i) as f32 * 0.03).sin() * 0.4);
				encoder.encode_vec_float(&pcm, 1275).unwrap()
			};
			let marked = mark(&packet, index % 2 == 0);
			assert_eq!(marked.len(), packet.len() + 2 + LENGTH);
			let samples = plain.decode_float(&packet, &mut a, false).unwrap();
			assert_eq!(
				padded.decode_float(&marked, &mut b, false).unwrap(),
				samples
			);
			assert_eq!(a[..samples], b[..samples]);
			assert_eq!(read(marked), (packet.clone(), Some(index % 2 == 0)));
			// Without a mark it stays what it is.
			assert_eq!(read(packet.clone()), (packet.clone(), None));
			packet[0] |= 1;
			assert_eq!(mark(&packet, true), packet, "two frames are left alone");
		}
		let full = vec![0xf8; MAX_OPUS - 4];
		assert_eq!(mark(&full, true), full);
	}

	#[test]
	fn garbage_is_never_a_mark_and_never_changes() {
		let marked = mark(&davey::OPUS_SILENCE_PACKET, true);
		for length in 0..marked.len() {
			let cut = marked[..length].to_vec();
			assert_eq!(read(cut.clone()), (cut, None));
		}
		for index in 0..marked.len() {
			let mut broken = marked.clone();
			broken[index] ^= 0x55;
			let (packet, said) = read(broken.clone());
			// Flags, the spare byte and the sound itself may differ; nothing else may.
			assert_eq!(said.is_some(), [3, 4, 11, 12].contains(&index), "{index}");
			assert_eq!(packet == broken, said.is_none());
		}
		let mut seed = 7u32;
		for length in 0..400 {
			let noise: Vec<u8> = (0..length)
				.map(|_| {
					seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
					(seed >> 24) as u8
				})
				.collect();
			assert_eq!(read(noise.clone()), (noise, None));
		}
	}

	#[test]
	fn a_change_is_said_three_times_and_survives_two_losses() {
		let start = Instant::now();
		let at = |tick: u32| start + Duration::from_millis(20) * tick;
		let mut teller = Teller::default();
		assert_eq!(teller.next(None, start), None);
		let said: Vec<_> = (0..350)
			.map(|tick| teller.next(Some(tick >= 200), at(tick)))
			.collect();
		let when = |away: bool| -> Vec<usize> {
			(0..350).filter(|tick| said[*tick] == Some(away)).collect()
		};
		assert_eq!(when(false), [0, 1, 2, 102]);
		assert_eq!(when(true), [200, 201, 202, 302]);

		let mut heard = Heard::default();
		assert!(!heard.hear(5, false, start));
		// The first two of the three are lost; the last alone makes the change.
		assert!(heard.hear(5, true, at(202)));
		assert!(!heard.hear(5, true, at(302)));
		assert_eq!(heard.away(), [5]);
		assert!(!heard.forget(None, at(302) + EVERY * 2));
		// Not heard any more: unknown is not away.
		assert!(heard.forget(None, at(302) + FORGET));
		assert!(heard.away().is_empty());
		assert!(heard.hear(6, true, start) && heard.forget(Some(6), start));
	}
}
