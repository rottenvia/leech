//! Carries "Ask to stream" between two Leech users of one call: silent direct messages through
//! `client_core::remote`, the notification, the share picker of the one who says yes, and the
//! way to the stream for the one who asked.
use crate::remote::{Outcome, peer_name as name};
use client_core::{
	State,
	remote::{Kind, Received, Signal, UNANSWERED},
};
use eframe::egui;
use model::{Id, notification_preferences::Sound};
use std::time::{Duration, Instant};
use ui::stream_ask::Request;

/// Someone declined is not shown again for this long, whatever their Leech sends.
const DECLINED: Duration = Duration::from_secs(30);

#[derive(Default)]
pub struct StreamAsk {
	/// This device's own request.
	asked: Option<(u64, Id)>,
	/// The one the notification shows.
	incoming: Option<(u64, Id)>,
	/// Said yes to: the picker is open.
	choosing: Option<(u64, Id)>,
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
				Request::Ask(peer) => {
					let mut id = [0; 8];
					if getrandom::fill(&mut id).is_ok() {
						let id = u64::from_le_bytes(id);
						self.asked = Some((id, peer));
						send(state, (id, peer), Kind::Show, "", &mut out);
					}
				}
				Request::Cancel => {
					if let Some(asked) = self.asked.take() {
						send(state, asked, Kind::ShowNo, "", &mut out);
					}
				}
				Request::Answer(true) => {
					out.focus = true;
					self.choosing = self.incoming.take();
					if let Some(asker) = self.choosing {
						send(state, asker, Kind::ShowYes, "", &mut out);
					}
				}
				Request::Answer(false) => {
					if let Some(asker) = self.incoming.take() {
						self.declined = Some((asker.1, Instant::now()));
						send(state, asker, Kind::ShowNo, "", &mut out);
					}
				}
				Request::Unanswered => {
					if let Some(asker) = self.incoming.take() {
						send(state, asker, Kind::ShowNo, UNANSWERED, &mut out);
					}
				}
			}
		}
		// The picker was closed without a share. A share shows in the call by itself.
		if let Some(asker) = self.choosing
			&& !ui.screen.open
			&& ui.screen.request.is_none()
		{
			self.choosing = None;
			if !ui.screen.busy {
				send(state, asker, Kind::ShowNo, "", &mut out);
			}
		}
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
			Kind::Show => {
				let declined = self
					.declined
					.is_some_and(|(who, at)| who == from && at.elapsed() < DECLINED);
				let other = self
					.incoming
					.or(self.choosing)
					.is_some_and(|(_, who)| who != from);
				if ui.screen.busy || self.choosing.is_some_and(|(_, who)| who == from) {
					// Sharing already, or about to choose: they see it when it starts.
					return;
				}
				if declined || other {
					send(state, this, Kind::ShowNo, "", out);
					return;
				}
				self.incoming = Some(this);
				let name = name(state, from);
				ui.stream_ask.incoming = Some((from, name, ui::remote::clock()));
				if ui.notification_options.allows(Sound::Message) {
					ui.notification_preview = Some(Sound::Message);
				}
				ctx.request_repaint();
			}
			Kind::ShowYes if self.asked == Some(this) => {
				if let Some(waiting) = &mut ui.stream_ask.waiting {
					waiting.choosing = true;
					waiting.since = ui::remote::clock();
				}
			}
			Kind::ShowNo if self.asked == Some(this) => {
				self.asked = None;
				let chose = ui
					.stream_ask
					.waiting
					.take()
					.is_some_and(|waiting| waiting.choosing);
				let name = name(state, from);
				ui.toasts.push(
					ui::design::Level::Info,
					if signal.token == UNANSWERED {
						format!("{name} did not answer")
					} else if chose {
						format!("{name} decided not to share")
					} else {
						format!("{name} declined to share")
					},
				);
			}
			Kind::ShowNo if self.incoming == Some(this) => {
				self.incoming = None;
				ui.stream_ask.incoming = None;
			}
			Kind::ShowNo if self.choosing == Some(this) => self.choosing = None,
			_ => {}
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
		if self.asked.is_none() && self.incoming.is_none() && self.choosing.is_none() {
			return;
		}
		let left = |held: &Option<(u64, Id)>| held.is_some_and(|(_, who)| !state.in_call(who));
		if left(&self.asked) {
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
		if left(&self.incoming) {
			self.incoming = None;
			ui.stream_ask.incoming = None;
		}
		if left(&self.choosing) {
			self.choosing = None;
		}
	}

	/// `--demo --demo-call --demo-ask=<state>`: menu, who, waiting, choosing or incoming.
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
				self.incoming = Some((1, peer));
				ui.stream_ask.incoming = Some((peer, name, since));
			}
			"waiting" | "choosing" => {
				self.asked = Some((1, peer));
				ui.stream_ask.waiting = Some(ui::stream_ask::Waiting {
					peer,
					name,
					since,
					choosing: which == "choosing",
					dialog: true,
				});
			}
			_ => {}
		}
	}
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
