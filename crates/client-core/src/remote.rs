//! Remote control signalling. Two Leech users in one call trade connection offers through
//! their direct messages: silent messages with a marker that Leech never shows, deleted by
//! their sender as soon as Discord confirms them. Other clients may glimpse one for a moment.
use crate::{Command, Event, State};
use model::Id;

/// Invisible separator and tag in front of the signal itself.
const MARK: &str = "\u{2063}lr1 ";
/// What other clients show for the moment the message exists.
const NOTE: &str = "-# Leech remote control · open Leech to answer ";
const SHOW_NOTE: &str = "-# Leech · asks you to share your screen · open Leech to answer ";
/// Nobody has to answer these: Leech does it by itself.
const QUIET_NOTE: &str = "-# Leech ";
/// Bounds a signal's body; offers stay under 400 characters.
const MAX_TOKEN: usize = 600;
/// The same for a [`Kind::Shows`]; the message stays under Discord's 2000.
const MAX_LIST: usize = 1700;
/// Longest name in it, in bytes.
const MAX_NAME: usize = 40;
/// Signals and deletions waiting for the desktop; anything past this is dropped.
const MAX_QUEUE: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
	/// The sender asks to control the recipient's PC.
	Ask,
	/// The sender offers control of its own PC, already set up.
	Give,
	/// Accepts an `Ask` or a `Give`, with the responder's offer.
	Yes,
	/// Declines, cancels or ends before a connection.
	No,
	/// What the recipient could stream? Their Leech answers by itself, with a `Shows`. Remote
	/// control has no part in this one or the four below; a Leech that does not know them hides
	/// them.
	ShowWhat,
	/// The answer: [`offers`].
	Shows,
	/// The sender asks for one of those, as [`choice`] says.
	Show,
	/// They said yes, and the stream starts.
	ShowYes,
	/// Declines or cancels a `Show`; the token says why when nobody declined.
	ShowNo,
}

/// The token of a `ShowNo` that ran out instead of being declined.
pub const UNANSWERED: &str = "late";
/// The token when what was asked for is closed by now.
pub const CLOSED: &str = "closed";
/// The token when it could not be shared.
pub const FAILED: &str = "failed";

/// Something a person could stream. A window goes by the name of its app: its title would tell
/// the page, the chat or the file that is open in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
	/// A whole screen instead of a window.
	pub screen: bool,
	pub name: String,
}

/// The token of a [`Kind::Shows`], as many as fit.
pub fn offers(offers: &[Offer]) -> String {
	let mut out = String::new();
	for offer in offers {
		// One name the other side refuses would cost them the whole list.
		let mut name = offer.name.replace(hidden, " ");
		if name.trim().is_empty() {
			name = "Window".to_owned();
		}
		let name = name.trim();
		let mut end = name.len().min(MAX_NAME);
		while !name.is_char_boundary(end) {
			end -= 1;
		}
		let kind = if offer.screen { 's' } else { 'w' };
		let line = format!("{kind}{}\n", &name[..end]);
		if out.len() + line.len() * 2 > MAX_LIST {
			break;
		}
		out.extend(line.bytes().map(|byte| format!("{byte:02x}")));
	}
	out
}

/// Reads one; the names are someone else's text, so nothing but words is left of them.
pub fn read_offers(token: &str) -> Option<Vec<Offer>> {
	let bytes = (0..token.len())
		.step_by(2)
		.map(|at| u8::from_str_radix(token.get(at..at + 2)?, 16).ok())
		.collect::<Option<Vec<_>>>()?;
	String::from_utf8(bytes)
		.ok()?
		.lines()
		.map(|line| {
			let name = line.get(1..)?.trim();
			(name.len() <= MAX_NAME && !name.is_empty() && !name.contains(hidden)).then(|| Offer {
				screen: line.starts_with('s'),
				name: name.to_owned(),
			})
		})
		.collect()
}

/// Characters that show nothing or turn the text around them.
fn hidden(c: char) -> bool {
	c.is_control()
		|| matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
}

/// The token of a [`Kind::Show`]: which one of the [`offers`], and whether with sound.
pub fn choice(index: usize, sound: bool) -> String {
	format!("{index}-{}", u8::from(sound))
}

pub fn read_choice(token: &str) -> Option<(usize, bool)> {
	let (index, sound) = token.split_once('-')?;
	Some((index.parse().ok()?, sound == "1"))
}

impl Kind {
	fn word(self) -> &'static str {
		match self {
			Self::Ask => "ask",
			Self::Give => "give",
			Self::Yes => "yes",
			Self::No => "no",
			Self::ShowWhat => "showwhat",
			Self::Shows => "shows",
			Self::Show => "show",
			Self::ShowYes => "showyes",
			Self::ShowNo => "showno",
		}
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signal {
	pub kind: Kind,
	pub session: u64,
	/// The sender's connection offer; empty for `No`.
	pub token: String,
}

impl Signal {
	pub fn encode(&self) -> String {
		let note = match self.kind {
			Kind::ShowWhat | Kind::Shows => QUIET_NOTE,
			Kind::Show | Kind::ShowYes | Kind::ShowNo => SHOW_NOTE,
			Kind::Ask | Kind::Give | Kind::Yes | Kind::No => NOTE,
		};
		format!(
			"@silent {note}{MARK}{} {:x} {}",
			self.kind.word(),
			self.session,
			self.token
		)
	}

	pub fn decode(content: &str) -> Option<Self> {
		let (_, body) = content.split_once(MARK)?;
		let mut words = body.split(' ');
		let kind = match words.next()? {
			"ask" => Kind::Ask,
			"give" => Kind::Give,
			"yes" => Kind::Yes,
			"no" => Kind::No,
			"showwhat" => Kind::ShowWhat,
			"shows" => Kind::Shows,
			"show" => Kind::Show,
			"showyes" => Kind::ShowYes,
			"showno" => Kind::ShowNo,
			_ => return None,
		};
		let session = u64::from_str_radix(words.next()?, 16).ok()?;
		let token = words.next().unwrap_or_default();
		let most = if kind == Kind::Shows {
			MAX_LIST
		} else {
			MAX_TOKEN
		};
		(words.next().is_none()
			&& token.len() <= most
			&& token
				.bytes()
				.all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'))
		.then(|| Self {
			kind,
			session,
			token: token.to_owned(),
		})
	}
}

/// Whether a message is a signal, which no timeline, notification or unread count shows.
pub fn is_signal(content: &str) -> bool {
	content.contains(MARK)
}

/// A signal from someone in this device's call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Received {
	pub from: Id,
	pub signal: Signal,
}

#[derive(Default)]
pub struct Remote {
	received: Vec<Received>,
	/// The ones about sharing a screen, which something else handles.
	shows: Vec<Received>,
	/// Signals for users whose direct message is still being opened, and whether the open
	/// was asked for.
	outbox: Vec<(Id, Signal, bool)>,
	/// Nonces of signals this device sent and has not seen confirmed.
	sent: Vec<String>,
	/// This device's own confirmed signals, to delete.
	deletes: Vec<(Id, Id)>,
}

impl State {
	/// Users in this device's connected call, other than this account: the only people remote
	/// control is offered to and accepted from.
	pub fn remote_peers(&self) -> Vec<Id> {
		let own = self.user.as_ref().map(|user| user.id);
		self.voice
			.active
			.as_ref()
			.filter(|call| call.phase.connected())
			.map(|call| {
				call.participants
					.iter()
					.map(|participant| participant.user)
					.filter(|user| Some(*user) != own)
					.collect()
			})
			.unwrap_or_default()
	}

	/// Whether `user` is in this device's call, also while it reconnects.
	pub fn in_call(&self, user: Id) -> bool {
		self.voice.active.as_ref().is_some_and(|call| {
			call.participants
				.iter()
				.any(|participant| participant.user == user)
		})
	}

	/// Sends a signal to someone in the call through their direct message, opening it first
	/// (without navigating) when there is none yet.
	pub fn send_remote_signal(&mut self, user: Id, signal: Signal) -> Option<Command> {
		if !self.in_call(user) {
			return None;
		}
		match self.remote_dm(user) {
			Some(channel) => Some(self.remote_send(channel, &signal)),
			None => {
				if self.remote.outbox.len() < MAX_QUEUE {
					self.remote.outbox.push((user, signal, false));
				}
				None
			}
		}
	}

	/// What the desktop sends now: deletions of confirmed signals, and signals whose direct
	/// message has opened. Also hands over the signals received since the last call.
	pub fn take_remote(&mut self) -> (Vec<Received>, Vec<Command>) {
		let mut commands = self
			.remote
			.deletes
			.drain(..)
			.map(|(channel, message)| Command::Delete { channel, message })
			.collect::<Vec<_>>();
		let waiting = std::mem::take(&mut self.remote.outbox);
		for (user, signal, requested) in waiting {
			if let Some(channel) = self.remote_dm(user) {
				commands.push(self.remote_send(channel, &signal));
			} else if !self.in_call(user) {
				// They left the call.
			} else if self.user_action_pending() {
				self.remote.outbox.push((user, signal, requested));
			} else if !requested {
				// Another signal for the same person may have asked already.
				let asked = self
					.remote
					.outbox
					.iter()
					.any(|(to, _, asked)| *to == user && *asked);
				let command = (!asked).then(|| self.request_remote_dm(user)).flatten();
				if asked || command.is_some() {
					commands.extend(command);
					self.remote.outbox.push((user, signal, true));
				}
			}
			// Asked, finished, and still no direct message: the open failed.
		}
		(std::mem::take(&mut self.remote.received), commands)
	}

	/// Signals about sharing a screen received since the last call.
	pub fn take_stream_asks(&mut self) -> Vec<Received> {
		std::mem::take(&mut self.remote.shows)
	}

	fn remote_dm(&self, user: Id) -> Option<Id> {
		self.channels
			.iter()
			.find(|channel| {
				channel.guild.is_none()
					&& channel.kind == 1
					&& channel.recipients.len() == 1
					&& channel.recipients[0].id == user
					&& !channel.recipients[0].webhook
			})
			.map(|channel| channel.id)
	}

	fn remote_send(&mut self, channel: Id, signal: &Signal) -> Command {
		self.send_sequence += 1;
		let epoch = std::time::SystemTime::now()
			.duration_since(std::time::UNIX_EPOCH)
			.unwrap_or_default()
			.as_millis();
		let nonce = crate::fingerprint::nonce(epoch, self.send_sequence);
		if self.remote.sent.len() >= MAX_QUEUE {
			self.remote.sent.remove(0);
		}
		self.remote.sent.push(nonce.clone());
		Command::Send {
			sticker: None,
			channel,
			content: signal.encode(),
			nonce,
			reply: None,
		}
	}

	/// Swallows everything about signals before the timeline, notifications or unread counts
	/// see it: received signals queue for the desktop, this device's own are deleted.
	pub(crate) fn intercept_remote(&mut self, event: &mut Event) -> bool {
		match event {
			Event::Message(message) if is_signal(&message.content) => {
				let own = self
					.user
					.as_ref()
					.is_some_and(|user| user.id == message.author.id);
				if !own
					&& self.remote_dm(message.author.id) == Some(message.channel)
					&& self.in_call(message.author.id)
					&& let Some(signal) = Signal::decode(&message.content)
				{
					let queue = match signal.kind {
						Kind::Ask | Kind::Give | Kind::Yes | Kind::No => &mut self.remote.received,
						_ => &mut self.remote.shows,
					};
					if queue.len() < MAX_QUEUE {
						queue.push(Received {
							from: message.author.id,
							signal,
						});
					}
				}
				true
			}
			Event::SendResult { nonce, result } => {
				let Some(index) = self.remote.sent.iter().position(|sent| sent == nonce) else {
					return false;
				};
				self.remote.sent.remove(index);
				if let Ok(message) = result
					&& self.remote.deletes.len() < MAX_QUEUE
				{
					self.remote.deletes.push((message.channel, message.id));
				}
				true
			}
			Event::History { messages, .. } => {
				messages.retain(|message| !is_signal(&message.content));
				false
			}
			Event::Patch(patch) => {
				matches!(&patch.content, model::Patch::Value(content) if is_signal(content))
			}
			_ => false,
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn signals_round_trip_and_reject_noise() {
		let signal = Signal {
			kind: Kind::Ask,
			session: 0xdead_beef_0042,
			token: "AbC-_09".into(),
		};
		let text = signal.encode();
		assert!(text.starts_with("@silent "));
		assert!(is_signal(&text));
		assert_eq!(Signal::decode(&text), Some(signal));
		let no = Signal {
			kind: Kind::No,
			session: 7,
			token: String::new(),
		};
		assert_eq!(Signal::decode(&no.encode()), Some(no));
		for (kind, token) in [
			(Kind::Show, ""),
			(Kind::ShowYes, ""),
			(Kind::ShowNo, UNANSWERED),
		] {
			let show = Signal {
				kind,
				session: 9,
				token: token.into(),
			};
			let text = show.encode();
			assert!(is_signal(&text) && text.contains("share your screen"));
			assert_eq!(Signal::decode(&text), Some(show));
		}
		for bad in [
			"hello",
			"\u{2063}lr1 take 1 x",
			"\u{2063}lr1 ask zz x",
			"\u{2063}lr1 ask 1 x y",
			"\u{2063}lr1 ask 1 <script>",
		] {
			assert_eq!(Signal::decode(bad), None, "{bad}");
		}
		let long = format!("\u{2063}lr1 ask 1 {}", "a".repeat(MAX_TOKEN + 1));
		assert_eq!(Signal::decode(&long), None);
	}

	#[test]
	fn what_someone_could_stream_travels_by_name_and_one_of_it_comes_back() {
		let offer = |screen, name: &str| Offer {
			screen,
			name: name.into(),
		};
		let some = vec![
			offer(true, "Entire screen"),
			offer(false, "Google Chrome"),
			offer(false, "Приложение ü 日本"),
		];
		let signal = Signal {
			kind: Kind::Shows,
			session: 3,
			token: offers(&some),
		};
		let text = signal.encode();
		assert!(!text.contains("Chrome"), "nobody reads it in passing");
		assert_eq!(Signal::decode(&text), Some(signal.clone()));
		assert_eq!(read_offers(&signal.token), Some(some));
		// Any number of long names stays one message Discord takes.
		let many = vec![offer(false, &"ж".repeat(200)); 64];
		let text = Signal {
			token: offers(&many),
			..signal
		}
		.encode();
		assert!(text.chars().count() < 2000, "{}", text.len());
		let read = read_offers(&Signal::decode(&text).unwrap().token).unwrap();
		assert!(read.len() > 15 && read.iter().all(|offer| offer.name.chars().count() == 20));

		// Whatever an app calls itself, the list arrives, in the same order.
		let odd = [
			offer(false, " \u{200e}Pho\ntos\u{202e} "),
			offer(true, "\u{feff}"),
		];
		let read = read_offers(&offers(&odd)).unwrap();
		assert_eq!(read, [offer(false, "Pho tos"), offer(true, "Window")]);

		let hex = |text: &str| -> String { text.bytes().map(|b| format!("{b:02x}")).collect() };
		assert_eq!(read_offers(""), Some(Vec::new()));
		for bad in [
			"7",
			"zz",
			"ff",
			"é7",
			&hex("w\n"),
			&hex("wa\u{202e}b"),
			&hex("wa\tb"),
			&hex(&format!("w{}", "a".repeat(41))),
		] {
			assert_eq!(read_offers(bad), None, "{bad}");
		}
		assert_eq!(read_choice(&choice(12, true)), Some((12, true)));
		assert_eq!(read_choice(&choice(0, false)), Some((0, false)));
		for bad in ["", "1", "-1", "x-1"] {
			assert_eq!(read_choice(bad), None, "{bad}");
		}
	}
}
