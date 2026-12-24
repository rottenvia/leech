//! Carries "Ask to stream" between two Leech users of one call: silent direct messages through
//! `client_core::remote`, what is open here for whoever asks, the notification, the share of the
//! one who says yes, and the way to the stream for the one who asked.
use crate::remote::{Outcome, peer_name as name};
use client_core::{
	State,
	remote::{self, CLOSED, FAILED, Kind, Offer, Received, Signal, UNANSWERED},
	screen::{Source, SourceId},
};
use eframe::egui;
use model::{Id, notification_preferences::Sound};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use ui::stream_ask::{Incoming, Request, Step};

/// Someone declined is not shown again for this long, whatever their Leech sends.
const DECLINED: Duration = Duration::from_secs(30);
/// Nobody gets this PC to send its list more often.
const LISTED: Duration = Duration::from_secs(1);

/// What one person was told they could ask for.
struct Listed {
	to: (u64, Id),
	/// When it was sent last.
	sent: Option<Instant>,
	/// The names are being looked up.
	scan: Option<mpsc::Receiver<Vec<(Source, Offer)>>>,
	offers: Vec<(Source, Offer)>,
}

#[derive(Default)]
pub struct StreamAsk {
	/// This device's own request.
	asked: Option<(u64, Id)>,
	/// One for each who asked what is open here.
	listed: Vec<Listed>,
	/// The one the notification shows, and what they want.
	incoming: Option<(u64, Id, SourceId, bool)>,
	/// Said yes to: the share starts.
	sharing: Option<(u64, Id)>,
	declined: Option<(Id, Instant)>,
	#[cfg(feature = "demo")]
	demo: bool,
}

impl StreamAsk {
	pub fn poll(
		&mut self,
		ui: &mut ui::MessagingUi,
		state: &mut State,
		ctx: &egui::Context,
	) -> Outcome {
		let mut out = Outcome::default();
		#[cfg(feature = "demo")]
		self.demo(ui, state, ctx);
		if let Some(text) = ui.stream_ask.expire() {
			ui.toasts.push(ui::design::Level::Info, text);
		}
		for received in state.take_stream_asks() {
			self.received(ui, state, received, ctx, &mut out);
		}
		for request in std::mem::take(&mut ui.stream_ask.requests) {
			match request {
				Request::List(peer) => {
					let mut id = [0; 8];
					if getrandom::fill(&mut id).is_ok() {
						let id = u64::from_le_bytes(id);
						self.asked = Some((id, peer));
						send(state, (id, peer), Kind::ShowWhat, "", &mut out);
					}
				}
				Request::Ask(index, sound) => {
					if let Some(asked) = self.asked {
						let choice = remote::choice(index, sound);
						send(state, asked, Kind::Show, &choice, &mut out);
					}
				}
				Request::Cancel { told } => {
					if let Some(asked) = self.asked.take().filter(|_| told) {
						send(state, asked, Kind::ShowNo, "", &mut out);
					}
				}
				Request::Answer(yes) => {
					let Some((session, peer, source, sound)) = self.incoming.take() else {
						continue;
					};
					let asker = (session, peer);
					if !yes {
						self.declined = Some((peer, Instant::now()));
						send(state, asker, Kind::ShowNo, "", &mut out);
					} else if ui.screen.busy {
						// Sharing already: they see it.
					} else if open(source) {
						ui.screen.share_best(source, sound);
						self.sharing = Some(asker);
						send(state, asker, Kind::ShowYes, "", &mut out);
					} else {
						ui.toasts
							.push(ui::design::Level::Info, "That window is closed by now");
						send(state, asker, Kind::ShowNo, CLOSED, &mut out);
					}
				}
				Request::Unanswered => {
					if let Some((session, peer, ..)) = self.incoming.take() {
						send(state, (session, peer), Kind::ShowNo, UNANSWERED, &mut out);
					}
				}
			}
		}
		// A share that never got going. One that did shows in the call by itself.
		if let Some(asker) = self.sharing
			&& ui.screen.request.is_none()
			&& (ui.screen.live || !ui.screen.busy)
		{
			self.sharing = None;
			if !ui.screen.live {
				send(state, asker, Kind::ShowNo, FAILED, &mut out);
			}
		}
		self.tell_open(state, ctx, &mut out);
		self.arrived(ui, state, &mut out);
		self.gone(ui, state);
		out
	}

	fn received(
		&mut self,
		ui: &mut ui::MessagingUi,
		state: &mut State,
		Received { from, signal }: Received,
		ctx: &egui::Context,
		out: &mut Outcome,
	) {
		let this = (signal.session, from);
		match signal.kind {
			// Answered without a word here: nothing is shown yet, and names are all they get.
			Kind::ShowWhat => {
				// Someone who is no friend, or the switch in the call's menu: screens only.
				let apps = ui.stream_ask.show_apps && state.friend(from).is_some();
				let before = self.listed.iter().position(|listed| listed.to.1 == from);
				let sent = before.and_then(|index| self.listed.swap_remove(index).sent);
				self.listed.push(Listed {
					to: this,
					sent,
					scan: scan(apps, state.demo, ctx),
					offers: Vec::new(),
				});
				client_core::journal::note("voice", "someone in the call asked what is open here");
			}
			Kind::Shows if self.asked == Some(this) => {
				if let Some(waiting) = &mut ui.stream_ask.waiting
					&& waiting.step == Step::Listing
					&& let Some(offers) = remote::read_offers(&signal.token)
				{
					waiting.go(Step::Choosing(offers));
					ctx.request_repaint();
				}
			}
			Kind::Show => {
				// Only something this PC offered them. Leech before 0.1.38 names nothing.
				let wanted = remote::read_choice(&signal.token).and_then(|(index, sound)| {
					let listed = self.listed.iter().find(|listed| listed.to == this)?;
					Some((listed.offers.get(index)?, sound))
				});
				let Some(((source, offer), sound)) = wanted else {
					send(state, this, Kind::ShowNo, UNANSWERED, out);
					return;
				};
				let declined = self
					.declined
					.is_some_and(|(who, at)| who == from && at.elapsed() < DECLINED);
				let other = self.incoming.is_some_and(|(_, who, ..)| who != from);
				if ui.screen.busy || self.sharing.is_some() {
					// Sharing already: they see it when it is on.
					return;
				}
				let may = state
					.voice
					.active
					.as_ref()
					.is_some_and(|call| state.can_stream(call.channel));
				if declined || other || !may || !open(source.id) {
					let why = if declined || other {
						""
					} else if may {
						CLOSED
					} else {
						FAILED
					};
					send(state, this, Kind::ShowNo, why, out);
					return;
				}
				self.incoming = Some((this.0, from, source.id, sound));
				ui.stream_ask.incoming = Some(Incoming {
					peer: from,
					name: name(state, from),
					since: ui::remote::clock(),
					what: offer.name.clone(),
					title: if offer.screen {
						String::new()
					} else {
						source.name.clone()
					},
					sound,
				});
				if ui.notification_options.allows(Sound::Message) {
					ui.notification_preview = Some(Sound::Message);
				}
				ctx.request_repaint();
			}
			Kind::ShowYes if self.asked == Some(this) => {
				if let Some(waiting) = &mut ui.stream_ask.waiting
					&& let Step::Asking(what) = &waiting.step
				{
					waiting.go(Step::Starting(what.clone()));
				}
			}
			Kind::ShowNo if self.asked == Some(this) => {
				self.asked = None;
				let what = match ui.stream_ask.waiting.take().map(|waiting| waiting.step) {
					Some(Step::Asking(what) | Step::Starting(what)) => what,
					_ => "that".to_owned(),
				};
				let name = name(state, from);
				ui.toasts.push(
					ui::design::Level::Info,
					match signal.token.as_str() {
						UNANSWERED => format!("{name} did not answer"),
						CLOSED => format!("{name} closed {what} meanwhile"),
						FAILED => format!("{name}'s Leech could not stream {what}"),
						_ => format!("{name} declined to stream {what}"),
					},
				);
			}
			Kind::ShowNo
				if self
					.incoming
					.is_some_and(|(session, who, ..)| (session, who) == this) =>
			{
				self.incoming = None;
				ui.stream_ask.incoming = None;
			}
			_ => {}
		}
	}

	/// Sends each list once it is there.
	fn tell_open(&mut self, state: &mut State, ctx: &egui::Context, out: &mut Outcome) {
		for listed in &mut self.listed {
			let Some(scan) = &listed.scan else { continue };
			let early = listed
				.sent
				.map_or(Duration::ZERO, |at| LISTED.saturating_sub(at.elapsed()));
			if !early.is_zero() {
				ctx.request_repaint_after(early);
				continue;
			}
			let Ok(found) = scan.try_recv() else { continue };
			let names: Vec<Offer> = found.iter().map(|(_, offer)| offer.clone()).collect();
			(listed.scan, listed.offers, listed.sent) = (None, found, Some(Instant::now()));
			send(state, listed.to, Kind::Shows, &remote::offers(&names), out);
		}
	}

	/// The stream asked for is on: straight to it.
	fn arrived(&mut self, ui: &mut ui::MessagingUi, state: &mut State, out: &mut Outcome) {
		let Some((_, peer)) = self.asked else {
			return;
		};
		let Some(call) = state.voice.active.as_ref().filter(|call| {
			call.participants
				.iter()
				.any(|participant| participant.user == peer && participant.streaming)
		}) else {
			return;
		};
		let channel = call.channel;
		self.asked = None;
		ui.stream_ask.waiting = None;
		if state.watch_stream(peer) {
			ui.voice_focus = Some(ui::StageFocus::Stream(peer));
			if state.selected != Some(channel) {
				out.commands.extend(state.select(channel));
			}
		}
	}

	/// Someone who left the call is asked and answered no longer, nor anyone once this device did.
	fn gone(&mut self, ui: &mut ui::MessagingUi, state: &State) {
		let left = |who: Id| !state.in_call(who);
		self.listed.retain(|listed| !left(listed.to.1));
		if self.asked.is_some_and(|(_, who)| left(who)) {
			self.asked = None;
			if let Some(waiting) = ui.stream_ask.waiting.take()
				&& state.voice.active.is_some()
			{
				ui.toasts.push(
					ui::design::Level::Info,
					format!("{} left the call", waiting.name),
				);
			}
		}
		if self.incoming.is_some_and(|(_, who, ..)| left(who)) {
			self.incoming = None;
			ui.stream_ask.incoming = None;
		}
	}

	/// `--demo --demo-call --demo-ask=<state>`: menu, who, listing, pick, waiting, starting or
	/// incoming.
	#[cfg(feature = "demo")]
	fn demo(&mut self, ui: &mut ui::MessagingUi, state: &State, ctx: &egui::Context) {
		if !state.demo || self.demo {
			return;
		}
		let Some(which) =
			std::env::args().find_map(|arg| arg.strip_prefix("--demo-ask=").map(str::to_owned))
		else {
			return;
		};
		// Once the call has settled.
		if ui::remote::clock() < 5.0 {
			ctx.request_repaint();
			return;
		}
		let peer = Id(2);
		let name = name(state, peer);
		let since = ui::remote::clock();
		self.demo = true;
		match which.as_str() {
			"menu" => ui.stream_ask.open_menu = Some(ui::stream_ask::Page::Main),
			"who" => ui.stream_ask.open_menu = Some(ui::stream_ask::Page::Who),
			"incoming" => {
				self.incoming = Some((1, peer, SourceId::Window(2), true));
				ui.stream_ask.incoming = Some(Incoming {
					peer,
					name,
					since,
					what: "Google Chrome".into(),
					title: "Weekend plans - Google Chrome".into(),
					sound: true,
				});
			}
			"listing" | "pick" | "waiting" | "starting" => {
				self.asked = Some((1, peer));
				let what = "Google Chrome".to_owned();
				ui.stream_ask.waiting = Some(ui::stream_ask::Waiting {
					peer,
					name,
					since,
					step: match which.as_str() {
						"listing" => Step::Listing,
						"pick" => Step::Choosing(
							demo_offers().into_iter().map(|(_, offer)| offer).collect(),
						),
						"waiting" => Step::Asking(what),
						_ => Step::Starting(what),
					},
					dialog: true,
				});
			}
			_ => {}
		}
	}
}

/// Looks up what is open here, off the interface's thread.
fn scan(
	apps: bool,
	demo: bool,
	ctx: &egui::Context,
) -> Option<mpsc::Receiver<Vec<(Source, Offer)>>> {
	let (send, receive) = mpsc::sync_channel(1);
	let wake = ctx.clone();
	std::thread::Builder::new()
		.name("open-apps".into())
		.spawn(move || {
			let found = if demo {
				demo_offers()
			} else {
				offered(discord_voice::screen::sources().unwrap_or_default(), |id| {
					apps.then(|| platform::open_apps::app_of(id)).flatten()
				})
			};
			let _ = send.send(found);
			wake.request_repaint();
		})
		.ok()?;
	Some(receive)
}

/// Screens first, then every window whose app has a name; more of one app are counted.
fn offered(sources: Vec<Source>, app_of: impl Fn(u64) -> Option<String>) -> Vec<(Source, Offer)> {
	let (screens, windows): (Vec<_>, Vec<_>) = sources
		.into_iter()
		.partition(|source| !matches!(source.id, SourceId::Window(_)));
	let several = screens.len() > 1;
	let mut out: Vec<(Source, Offer)> = screens
		.into_iter()
		.enumerate()
		.map(|(index, source)| {
			let name = if several {
				format!("Screen {}", index + 1)
			} else {
				"Entire screen".to_owned()
			};
			(source, Offer { screen: true, name })
		})
		.collect();
	let mut seen = std::collections::HashMap::<String, usize>::new();
	for source in windows {
		let SourceId::Window(id) = source.id else {
			continue;
		};
		let Some(name) = app_of(id) else { continue };
		let count = seen.entry(name.clone()).or_default();
		*count += 1;
		let name = match *count {
			1 => name,
			count => format!("{name} {count}"),
		};
		let screen = false;
		out.push((source, Offer { screen, name }));
	}
	out
}

/// Whether it can still be shared.
fn open(source: SourceId) -> bool {
	match source {
		SourceId::Window(id) if cfg!(all(target_os = "windows", not(test))) => {
			platform::open_apps::app_of(id).is_some()
		}
		_ => true,
	}
}

fn demo_offers() -> Vec<(Source, Offer)> {
	let mut sources = vec![Source {
		id: SourceId::Display(1),
		name: "Display 1".into(),
	}];
	let apps = [
		"Google Chrome",
		"Counter-Strike 2",
		"Spotify",
		"Visual Studio Code",
		"Google Chrome",
		"Adobe Premiere Pro 2025 Media Encoder",
	];
	sources.extend((2..).zip(apps).map(|(id, app)| Source {
		id: SourceId::Window(id),
		name: format!("Something private - {app}"),
	}));
	offered(sources, |id| Some(apps[id as usize - 2].to_owned()))
}

fn send(state: &mut State, (session, peer): (u64, Id), kind: Kind, token: &str, out: &mut Outcome) {
	let token = token.to_owned();
	out.commands.extend(state.send_remote_signal(
		peer,
		Signal {
			kind,
			session,
			token,
		},
	));
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_names_leave_this_pc_and_windows_without_one_stay_out() {
		let source = |id, name: &str| Source {
			id,
			name: name.into(),
		};
		let list = offered(
			vec![
				source(SourceId::Window(5), "My bank - Chrome"),
				source(SourceId::Display(1), "DELL U2720Q"),
				source(SourceId::Window(6), "Some helper"),
				source(SourceId::Window(7), "Letter to Kim - Chrome"),
			],
			|id| (id != 6).then(|| "Chrome".to_owned()),
		);
		let names: Vec<&str> = list.iter().map(|(_, offer)| offer.name.as_str()).collect();
		assert_eq!(names, ["Entire screen", "Chrome", "Chrome 2"]);
		assert_eq!(list[2].0.id, SourceId::Window(7), "a name keeps its window");
		let offers: Vec<Offer> = list.into_iter().map(|(_, offer)| offer).collect();
		let sent = remote::read_offers(&remote::offers(&offers)).unwrap();
		assert_eq!(sent, offers);
		assert!(!sent.iter().any(|offer| offer.name.contains("bank")));
		// Nobody else than a friend: the screens alone.
		let screens = [1, 2].map(|id| source(SourceId::Display(id), "x"));
		let list = offered(screens.to_vec(), |_| None);
		assert_eq!(list[1].1.name, "Screen 2");
	}

	#[test]
	#[ignore = "prints the names of the apps open on this PC"]
	fn what_is_open_here() {
		let started = Instant::now();
		let sources = discord_voice::screen::sources().unwrap();
		for (_, offer) in offered(sources, platform::open_apps::app_of) {
			println!("{}", offer.name);
		}
		println!("{} ms", started.elapsed().as_millis());
	}

	/// One of the two; each sees the other as user 2 of the fixture.
	struct Side {
		state: State,
		ui: ui::MessagingUi,
		ask: StreamAsk,
	}

	const OTHER: Id = Id(2);

	impl Side {
		fn new() -> Self {
			let mut state = test_support::call_demo_state();
			state.gateway_connected = true;
			state.voice.simulated = true;
			Self {
				state,
				ui: ui::MessagingUi::default(),
				ask: StreamAsk::default(),
			}
		}

		/// What it sends after `heard`. Never brings its window up.
		fn hear(&mut self, heard: Vec<Signal>) -> Vec<Signal> {
			let ctx = egui::Context::default();
			let mut out = Outcome::default();
			for signal in heard {
				let received = Received {
					from: OTHER,
					signal,
				};
				self.ask
					.received(&mut self.ui, &mut self.state, received, &ctx, &mut out);
			}
			let started = Instant::now();
			loop {
				let more = self.ask.poll(&mut self.ui, &mut self.state, &ctx);
				out.commands.extend(more.commands);
				assert!(!out.focus && !more.focus, "the window stays where it is");
				let looking = self.ask.listed.iter().any(|listed| listed.scan.is_some());
				if !looking || started.elapsed() > Duration::from_secs(20) {
					break;
				}
				std::thread::sleep(Duration::from_millis(5));
			}
			let sent = |command| match command {
				client_core::Command::Send { content, .. } => Signal::decode(&content),
				_ => None,
			};
			out.commands.into_iter().filter_map(sent).collect()
		}

		fn wants(&mut self, request: Request) -> Vec<Signal> {
			match &request {
				Request::List(peer) => {
					self.ui.stream_ask.waiting = Some(ui::stream_ask::Waiting {
						peer: *peer,
						name: "Robin".into(),
						since: ui::remote::clock(),
						step: Step::Listing,
						dialog: true,
					});
				}
				Request::Ask(..) => {
					let waiting = self.ui.stream_ask.waiting.as_mut().unwrap();
					waiting.go(Step::Asking("it".into()));
				}
				_ => self.ui.stream_ask.incoming = None,
			}
			self.ui.stream_ask.requests.push(request);
			self.hear(Vec::new())
		}

		fn step(&self) -> Option<&Step> {
			let waiting = self.ui.stream_ask.waiting.as_ref();
			waiting.map(|waiting| &waiting.step)
		}
	}

	#[test]
	fn the_one_asked_hears_of_it_only_once_a_window_was_chosen_and_starts_it_with_one_yes() {
		let (mut asker, mut other) = (Side::new(), Side::new());
		let list = other.hear(asker.wants(Request::List(OTHER)));
		assert!(other.ui.stream_ask.incoming.is_none(), "nothing shows yet");
		assert!(other.ui.notification_preview.is_none(), "nor sounds");
		assert!(asker.hear(list).is_empty());
		let Some(Step::Choosing(offers)) = asker.step() else {
			panic!("{:?}", asker.step());
		};
		assert_eq!(offers[1].name, "Google Chrome");

		assert!(other.hear(asker.wants(Request::Ask(1, true))).is_empty());
		let shown = other.ui.stream_ask.incoming.as_ref().expect("the notice");
		assert_eq!((shown.what.as_str(), shown.sound), ("Google Chrome", true));
		assert!(shown.title.contains("private"), "their own PC may say it");
		assert!(
			other.ui.screen.request.is_none(),
			"nothing starts by itself"
		);
		let yes = other.wants(Request::Answer(true));
		assert!(asker.hear(yes).is_empty());
		assert!(matches!(asker.step(), Some(Step::Starting(_))));
		let Some(ui::screen::Request::Start(settings)) = other.ui.screen.request.take() else {
			panic!("no share");
		};
		assert_eq!(settings.source, SourceId::Window(2));
		assert_eq!((settings.height, settings.fps), (1080, 60));
		assert!(settings.audio && settings.valid());
		// It never got going: whoever waits hears so instead of waiting on.
		let failed = other.hear(Vec::new());
		assert_eq!(failed[0].token, FAILED);
		assert!(asker.hear(failed).is_empty() && asker.step().is_none());
	}

	#[test]
	fn a_no_lasts_a_while_and_only_what_was_offered_can_be_asked_for() {
		let (mut asker, mut other) = (Side::new(), Side::new());
		let list = other.hear(asker.wants(Request::List(OTHER)));
		asker.hear(list);
		other.hear(asker.wants(Request::Ask(2, false)));
		assert!(!other.ui.stream_ask.incoming.as_ref().unwrap().sound);
		let no = other.wants(Request::Answer(false));
		assert_eq!((no[0].kind, no[0].token.as_str()), (Kind::ShowNo, ""));
		asker.hear(no);
		assert!(asker.step().is_none() && other.ui.screen.request.is_none());
		// Asked again right away: no by itself, without a notification.
		let list = other.hear(asker.wants(Request::List(OTHER)));
		asker.hear(list);
		let no = other.hear(asker.wants(Request::Ask(2, false)));
		assert_eq!(no[0].kind, Kind::ShowNo);
		assert!(other.ui.stream_ask.incoming.is_none());

		let mut other = Side::new();
		let session = 9;
		let ask = |token: String| Signal {
			kind: Kind::Show,
			session,
			token,
		};
		// Nothing offered, by an older Leech without a word of what, and past the list's end.
		for token in [remote::choice(0, true), String::new()] {
			assert_eq!(other.hear(vec![ask(token)])[0].kind, Kind::ShowNo);
		}
		let what = Signal {
			kind: Kind::ShowWhat,
			session,
			token: String::new(),
		};
		assert_eq!(other.hear(vec![what])[0].kind, Kind::Shows);
		let past = other.hear(vec![ask(remote::choice(99, true))]);
		assert_eq!(past[0].kind, Kind::ShowNo);
		assert!(other.ui.stream_ask.incoming.is_none());
	}
}
