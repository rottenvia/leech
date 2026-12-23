//! Asking someone in the call to share their screen: the twin of remote control's Access, from
//! the share button's menu. The one asked gets a notification, and their share picker once they
//! say yes; nothing is ever shared without their own choice there. The desktop carries the
//! requests and takes the asker to the stream when it starts.
use crate::{
	design, dialog,
	icons::Icon,
	overlay,
	remote::{
		ANSWER_SECS, NOTICE_EDGE, NOTICE_GAP, NOTICE_LEAVES, NOTICE_SECS, NOTICE_SIZE, Notice,
		Wait, access_row, clock, menu_heading, notification_card, peer_name, person_row,
		state_user, waiting_scene,
	},
};
use model::Id;

pub(crate) const REQUEST_TITLE: &str = "Leech stream request";
/// How long someone who said yes may take to choose what to share.
const CHOOSE_SECS: f64 = 300.0;

pub enum Request {
	Ask(Id),
	/// The one waited for hears that it is no longer wanted.
	Cancel,
	/// The answer to who asked: yes opens the share picker.
	Answer(bool),
	/// Nobody answered the notification.
	Unanswered,
}

/// This device's user asked `peer` for a stream.
pub struct Waiting {
	pub peer: Id,
	pub name: String,
	pub since: f64,
	/// They said yes and choose what to share.
	pub choosing: bool,
	/// The dialog shows; closing it leaves the request running.
	pub dialog: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Page {
	Main,
	Who,
}

#[derive(Default)]
pub struct StreamAsk {
	pub requests: Vec<Request>,
	pub waiting: Option<Waiting>,
	/// Who asks for this device's screen, and since when.
	pub incoming: Option<(Id, String, f64)>,
	/// The share button whose menu is open, and its page.
	menu: Option<(egui::Id, Page)>,
	/// The offline preview opens the menu of the first button it draws.
	pub open_menu: Option<Page>,
	notice: Option<Notice>,
}

impl StreamAsk {
	/// The notification is up or on its way.
	pub fn shows_windows(&self) -> bool {
		self.incoming.is_some() || self.notice.is_some()
	}

	/// Gives up on what nobody answered in time, on either side, and says so.
	pub fn expire(&mut self) -> Option<String> {
		let now = clock();
		if let Some((_, name, since)) = &self.incoming
			&& now - since > NOTICE_SECS
		{
			let text = format!("{name} asked you to share your screen");
			self.incoming = None;
			self.requests.push(Request::Unanswered);
			return Some(text);
		}
		let waiting = self.waiting.as_ref()?;
		let limit = if waiting.choosing {
			CHOOSE_SECS
		} else {
			ANSWER_SECS
		};
		if now - waiting.since <= limit {
			return None;
		}
		let text = if waiting.choosing {
			format!("{} did not start sharing", waiting.name)
		} else {
			format!("{} did not answer", waiting.name)
		};
		self.waiting = None;
		self.requests.push(Request::Cancel);
		Some(text)
	}

	fn ask(&mut self, peer: Id, name: String) {
		self.requests.push(Request::Ask(peer));
		self.waiting = Some(Waiting {
			peer,
			name,
			since: clock(),
			choosing: false,
			dialog: true,
		});
		self.menu = None;
	}

	pub(crate) fn menu_open(&self, button: egui::Id) -> bool {
		self.menu.is_some_and(|(open, _)| open == button)
	}
}

/// Who in the call could be asked: everyone else who is not sharing yet.
fn askable(state: &client_core::State) -> Vec<Id> {
	let streaming = |user: &Id| {
		state.voice.active.as_ref().is_some_and(|call| {
			call.participants
				.iter()
				.any(|participant| participant.user == *user && participant.streaming)
		})
	};
	let mut peers = state.remote_peers();
	peers.retain(|user| !streaming(user));
	peers
}

impl crate::MessagingUi {
	/// The share button's right click: asking someone for their stream, a picture only this
	/// device's user sees, and the faces put away over the desktop.
	pub(crate) fn share_menu(&mut self, response: &egui::Response, state: &client_core::State) {
		let ask = &mut self.stream_ask;
		// Also over a button that is off: asking someone else needs no right to share here.
		if response.contains_pointer()
			&& response
				.ctx
				.input(|input| input.pointer.secondary_clicked())
		{
			ask.menu = (!ask.menu_open(response.id)).then_some((response.id, Page::Main));
		}
		if let Some(page) = ask.open_menu.take() {
			ask.menu = Some((response.id, page));
		}
		let Some((_, page)) = ask.menu.filter(|(open, _)| *open == response.id) else {
			return;
		};
		let mut open = true;
		egui::Popup::menu(response)
			.id(response.id.with(("share-menu", page == Page::Who)))
			.close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
			.open_bool(&mut open)
			.show(|ui| match page {
				Page::Main => self.share_menu_main(ui, state),
				Page::Who => self.share_menu_who(ui, state),
			});
		// A row that led to the next page changed it already.
		if !open && self.stream_ask.menu.is_some_and(|(_, now)| now == page) {
			self.stream_ask.menu = None;
		}
	}

	fn share_menu_main(&mut self, ui: &mut egui::Ui, state: &client_core::State) {
		let peers = askable(state);
		let others = state.remote_peers();
		let (detail, enabled) = match (&self.stream_ask.waiting, peers.as_slice()) {
			(Some(waiting), _) => (format!("Waiting for {}", waiting.name), true),
			(None, [peer]) => (
				format!("Ask {} to share their screen", peer_name(state, *peer)),
				true,
			),
			(None, [_, ..]) => ("Ask someone to share their screen".to_owned(), true),
			(None, []) if others.is_empty() => ("Nobody else is in the call yet".to_owned(), false),
			(None, []) => ("Everyone here is already sharing".to_owned(), false),
		};
		// Wide enough for the name; a very long one still ends in an ellipsis.
		let text = ui
			.painter()
			.layout_no_wrap(
				detail.clone(),
				egui::FontId::proportional(12.5),
				egui::Color32::WHITE,
			)
			.size()
			.x;
		ui.set_width((text + 72.0).clamp(272.0, 380.0));
		let row = ui
			.add_enabled_ui(enabled, |ui| {
				access_row(ui, "Ask to stream", &detail, |painter, rect, color| {
					crate::icons::paint(painter, Icon::ScreenShare, rect, color);
				})
			})
			.inner;
		if row.clicked() {
			if let Some(waiting) = &mut self.stream_ask.waiting {
				waiting.dialog = true;
				self.stream_ask.menu = None;
			} else if let [peer] = peers[..] {
				self.stream_ask.ask(peer, peer_name(state, peer));
			} else if let Some((_, page)) = &mut self.stream_ask.menu {
				*page = Page::Who;
			}
		}
		ui.separator();
		if design::menu_item(ui, Some(Icon::Window), "Stream to yourself", false).clicked() {
			self.screen.launch_local(state);
			self.stream_ask.menu = None;
		}
		if self.stream_viewers.any_hidden()
			&& design::menu_item(ui, Some(Icon::People), "Show hidden viewers", false).clicked()
		{
			self.stream_viewers.show_hidden(clock());
			self.stream_ask.menu = None;
		}
	}

	/// Whose screen: everyone who could share, by avatar and name.
	fn share_menu_who(&mut self, ui: &mut egui::Ui, state: &client_core::State) {
		let peers = askable(state);
		if peers.is_empty() {
			self.stream_ask.menu = None;
			return;
		}
		ui.set_width(248.0);
		let colors = design::palette(ui);
		design::window_menu(ui, |ui| {
			menu_heading(ui, "Ask to stream · who?", None, &colors);
			for peer in peers {
				let name = peer_name(state, peer);
				let user = state_user(state, peer);
				if person_row(ui, &mut self.avatars, user, state.demo, &name).clicked() {
					self.stream_ask.ask(peer, name);
				}
			}
		});
	}

	/// The notification over everything, and the dialog of the one who waits.
	pub fn show_stream_ask(&mut self, ctx: &egui::Context, state: &client_core::State) {
		self.stream_ask_notification(ctx, state);
		if self.window_hidden {
			return;
		}
		let Some(waiting) = self
			.stream_ask
			.waiting
			.as_mut()
			.filter(|waiting| waiting.dialog)
		else {
			return;
		};
		let elapsed = clock() - waiting.since;
		let wait = if waiting.choosing {
			Wait::Choosing
		} else {
			Wait::Asking
		};
		let mut cancel = false;
		let response = dialog::Dialog::new("stream-ask-waiting", "Asking for a stream")
			.width(400.0)
			.show(ctx, |body| {
				body.content(|ui| waiting_scene(ui, &waiting.name, elapsed, wait));
				body.footer(|ui| {
					cancel = dialog::action(ui, "Cancel", dialog::Action::Neutral).clicked();
				});
			});
		// Closing only hides it; the share button's menu brings it back.
		if response.close {
			waiting.dialog = false;
		}
		if cancel {
			self.stream_ask.waiting = None;
			self.stream_ask.requests.push(Request::Cancel);
		}
		ctx.request_repaint();
	}

	/// Remote control's notification with another wish; above that one while both are up.
	fn stream_ask_notification(&mut self, ctx: &egui::Context, state: &client_core::State) {
		let now = clock();
		let slot = &mut self.stream_ask.notice;
		if let Some((peer, name, since)) = &self.stream_ask.incoming {
			if slot.as_ref().is_none_or(|notice| notice.since != *since) {
				*slot = Some(Notice {
					peer: *peer,
					name: name.clone(),
					give: false,
					since: *since,
					shown: None,
					gone: None,
				});
			}
		} else {
			if let Some(notice) = slot {
				notice.gone.get_or_insert(now);
			}
			slot.take_if(|notice| {
				notice.shown.is_none() || notice.gone.is_some_and(|gone| now - gone > NOTICE_LEAVES)
			});
		}
		let Some(notice) = slot else {
			return;
		};
		let size = NOTICE_SIZE + egui::vec2(NOTICE_GAP + NOTICE_EDGE, 2.0 * NOTICE_GAP);
		let mut corner =
			self.monitors.primary.max - egui::vec2(0.0, 48.0 + NOTICE_EDGE - NOTICE_GAP);
		if matches!(
			self.remote.phase,
			crate::remote::Phase::Incoming { opened: false, .. }
		) {
			corner.y -= NOTICE_SIZE.y + 12.0;
		}
		let user = state_user(state, notice.peer).cloned();
		let mut clicked = None;
		overlay::window(
			ctx,
			REQUEST_TITLE,
			egui::Rect::from_min_size(corner - size, size),
			|ui| {
				clicked = notification_card(
					ui,
					&mut self.avatars,
					user.as_ref(),
					state.demo,
					notice,
					[
						"asks you to share your screen",
						"Click to choose what to show",
					],
					now,
				);
			},
		);
		ctx.request_repaint();
		if let Some(yes) = clicked.filter(|_| notice.gone.is_none()) {
			self.stream_ask.incoming = None;
			self.stream_ask.requests.push(Request::Answer(yes));
			if yes {
				self.screen.answer_ask(state);
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_people_who_do_not_share_yet_are_asked_and_each_side_gives_up_in_time() {
		let mut state = test_support::call_demo_state();
		let call = state.voice.active.as_mut().expect("a call");
		call.phase = client_core::voice::Phase::Connected;
		let own = state.user.as_ref().unwrap().id;
		let everyone: Vec<Id> = state.remote_peers();
		assert!(!everyone.is_empty() && !everyone.contains(&own));
		assert_eq!(askable(&state), everyone);
		let call = state.voice.active.as_mut().unwrap();
		let sharing = everyone[0];
		for participant in &mut call.participants {
			participant.streaming = participant.user == sharing;
		}
		assert!(!askable(&state).contains(&sharing));

		let mut ask = StreamAsk::default();
		ask.ask(Id(7), "Robin".into());
		assert!(matches!(ask.requests[..], [Request::Ask(Id(7))]));
		assert!(ask.expire().is_none());
		ask.waiting.as_mut().unwrap().since = clock() - ANSWER_SECS - 1.0;
		ask.waiting.as_mut().unwrap().choosing = true;
		assert!(ask.expire().is_none(), "choosing takes longer");
		ask.waiting.as_mut().unwrap().choosing = false;
		assert_eq!(ask.expire().unwrap(), "Robin did not answer");
		assert!(ask.waiting.is_none());
		ask.incoming = Some((Id(8), "Kim".into(), clock() - NOTICE_SECS - 1.0));
		assert!(ask.expire().is_some());
		assert!(ask.incoming.is_none());
		assert!(matches!(
			ask.requests[1..],
			[Request::Cancel, Request::Unanswered]
		));
	}
}
