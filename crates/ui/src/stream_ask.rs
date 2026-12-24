//! Asking someone in the call for a stream: the twin of remote control's Access, from the share
//! button's menu. The one who asks sees which apps the other has open, by name and closed, and
//! picks one, with sound or without. Only then does the other hear of it: a notification says
//! which, and their yes there starts the stream without bringing Leech up. The desktop carries
//! the requests and takes the asker to the stream when it starts.
use crate::{
	design, dialog,
	icons::Icon,
	overlay,
	remote::{
		ANSWER_SECS, Click, NOTICE_EDGE, NOTICE_GAP, NOTICE_LEAVES, NOTICE_SECS, NOTICE_SIZE,
		Notice, Wait, access_row, clock, initial, menu_heading, notification_card, peer_name,
		person_row, state_user, waiting_scene,
	},
};
use client_core::remote::Offer;
use model::Id;

pub(crate) const REQUEST_TITLE: &str = "Leech stream request";
/// Their Leech tells what is open by itself, so it is quick or does not know the question.
const LIST_SECS: f64 = 12.0;
/// How long a stream takes to start at most, once they said yes.
const START_SECS: f64 = 30.0;

pub enum Request {
	/// What could this one stream?
	List(Id),
	/// That one of their list, with sound or without.
	Ask(usize, bool),
	/// No longer wanted. The other hears so when they were asked for something already.
	Cancel { told: bool },
	/// The answer to who asked: yes starts the stream.
	Answer(bool),
	/// Nobody answered the notification.
	Unanswered,
}

/// How far this device's own request got.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Step {
	/// Their Leech is asked what is open.
	Listing,
	/// This device's user chooses from it. The other does not know yet.
	Choosing(Vec<Offer>),
	/// They were asked for this one.
	Asking(String),
	/// They said yes to it, and the stream starts.
	Starting(String),
}

/// This device's user asks `peer` for a stream.
pub struct Waiting {
	pub peer: Id,
	pub name: String,
	/// When the step began.
	pub since: f64,
	pub step: Step,
	/// The dialog shows; closing it leaves a request that is out running.
	pub dialog: bool,
}

impl Waiting {
	pub fn go(&mut self, step: Step) {
		(self.step, self.since) = (step, clock());
	}

	/// The other one knows of it.
	fn told(&self) -> bool {
		matches!(self.step, Step::Asking(_) | Step::Starting(_))
	}
}

/// Someone asks for this device's window or screen.
pub struct Incoming {
	pub peer: Id,
	pub name: String,
	pub since: f64,
	/// The app, or the whole screen.
	pub what: String,
	/// The window's title, which only this device knows.
	pub title: String,
	pub sound: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Page {
	Main,
	Who,
}

pub struct StreamAsk {
	pub requests: Vec<Request>,
	pub waiting: Option<Waiting>,
	pub incoming: Option<Incoming>,
	/// Friends in the call may see the names of the apps open here, to ask for one.
	pub show_apps: bool,
	/// The next request is for the sound as well.
	sound: bool,
	/// The share button whose menu is open, and its page.
	menu: Option<(egui::Id, Page)>,
	/// The offline preview opens the menu of the first button it draws.
	pub open_menu: Option<Page>,
	notice: Option<Notice>,
	/// What the notification says, which stays while it slides away.
	words: [String; 2],
}

impl Default for StreamAsk {
	fn default() -> Self {
		Self {
			requests: Vec::new(),
			waiting: None,
			incoming: None,
			show_apps: true,
			sound: true,
			menu: None,
			open_menu: None,
			notice: None,
			words: Default::default(),
		}
	}
}

impl StreamAsk {
	/// The notification is up or on its way.
	pub fn shows_windows(&self) -> bool {
		self.incoming.is_some() || self.notice.is_some()
	}

	/// Gives up on what nobody answered in time, on either side, and says so.
	pub fn expire(&mut self) -> Option<String> {
		let now = clock();
		if let Some(Incoming {
			name, since, what, ..
		}) = &self.incoming
			&& now - since > NOTICE_SECS
		{
			let text = format!("{name} asked to see {what}");
			self.incoming = None;
			self.requests.push(Request::Unanswered);
			return Some(text);
		}
		let waiting = self.waiting.as_ref()?;
		let name = &waiting.name;
		let (limit, text) = match &waiting.step {
			Step::Listing => (
				LIST_SECS,
				format!("{name}'s Leech did not answer. It may need the newest version"),
			),
			Step::Choosing(_) => return None,
			Step::Asking(_) => (ANSWER_SECS, format!("{name} did not answer")),
			Step::Starting(_) => (START_SECS, format!("{name}'s stream did not start")),
		};
		if now - waiting.since <= limit {
			return None;
		}
		let told = waiting.told();
		self.waiting = None;
		self.requests.push(Request::Cancel { told });
		Some(text)
	}

	/// Opens the choice of what `peer` could stream; they do not hear of it.
	fn ask(&mut self, peer: Id, name: String) {
		self.requests.push(Request::List(peer));
		self.waiting = Some(Waiting {
			peer,
			name,
			since: clock(),
			step: Step::Listing,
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
				format!("Pick one of {}'s windows", peer_name(state, *peer)),
				true,
			),
			(None, [_, ..]) => ("Pick one of someone's windows".to_owned(), true),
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
		let StreamAsk {
			waiting: slot,
			requests,
			sound,
			..
		} = &mut self.stream_ask;
		let Some(waiting) = slot.as_mut().filter(|waiting| waiting.dialog) else {
			return;
		};
		let elapsed = clock() - waiting.since;
		let name = waiting.name.clone();
		let mut cancel = false;
		let close = if let Step::Listing | Step::Choosing(_) = waiting.step {
			let mut chosen = None;
			let mut again = false;
			let dialog =
				dialog::Dialog::new("stream-ask-choice", format!("What should {name} stream?"))
					.subtitle(if waiting.step == Step::Listing {
						format!("Looking up what {name} has open. {name} does not notice.")
					} else {
						format!(
							"These are the apps {name} has open. You see nothing of them until {name} accepts."
						)
					})
					.width(568.0)
					.show(ctx, |body| {
						body.scroll(236.0, |ui| {
							chosen = match &waiting.step {
								Step::Choosing(offers) => choice(ui, offers),
								_ => {
									closed_tiles(ui, elapsed as f32);
									None
								}
							};
						});
						body.footer(|ui| {
							cancel =
								dialog::action(ui, "Cancel", dialog::Action::Neutral).clicked();
							ui.add_enabled_ui(waiting.step != Step::Listing, |ui| {
								again = design::text_action(ui, "Refresh").clicked();
							});
							ui.with_layout(
								egui::Layout::left_to_right(egui::Align::Center),
								|ui| {
									sound_switch(ui, sound);
								},
							);
						});
					});
			if again {
				requests.push(Request::List(waiting.peer));
				waiting.go(Step::Listing);
			} else if let (Some(index), Step::Choosing(offers)) = (chosen, &waiting.step) {
				let what = offers[index].name.clone();
				requests.push(Request::Ask(index, *sound));
				waiting.go(Step::Asking(what));
			}
			// Nobody was asked yet, so nothing goes on without the dialog.
			cancel |= dialog.close;
			false
		} else {
			let (wait, title) = match &waiting.step {
				Step::Asking(what) => (Wait::Asking, format!("Asking for {what}")),
				_ => (Wait::Starting, "Starting the stream".to_owned()),
			};
			let dialog = dialog::Dialog::new("stream-ask-waiting", title)
				.width(400.0)
				.show(ctx, |body| {
					body.content(|ui| waiting_scene(ui, &name, elapsed, wait));
					body.footer(|ui| {
						cancel = dialog::action(ui, "Cancel", dialog::Action::Neutral).clicked();
					});
				});
			// Closing only hides it; the share button's menu brings it back.
			dialog.close
		};
		if close {
			waiting.dialog = false;
		}
		if cancel {
			let told = waiting.told();
			*slot = None;
			requests.push(Request::Cancel { told });
		}
		ctx.request_repaint();
	}

	/// Remote control's notification with another wish; above that one while both are up.
	fn stream_ask_notification(&mut self, ctx: &egui::Context, state: &client_core::State) {
		let now = clock();
		let slot = &mut self.stream_ask.notice;
		if let Some(incoming) = &self.stream_ask.incoming {
			if slot
				.as_ref()
				.is_none_or(|notice| notice.since != incoming.since)
			{
				*slot = Some(Notice {
					peer: incoming.peer,
					name: incoming.name.clone(),
					give: false,
					since: incoming.since,
					shown: None,
					gone: None,
				});
				let sound = if incoming.sound {
					"With sound"
				} else {
					"Without sound"
				};
				self.stream_ask.words = [
					format!("wants to see {}", incoming.what),
					if incoming.title.is_empty() || incoming.title == incoming.what {
						sound.to_owned()
					} else {
						format!("{sound} · {}", incoming.title)
					},
				];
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
		let words = &self.stream_ask.words;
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
					[&words[0], &words[1], "Accept"],
					now,
				);
			},
		);
		ctx.request_repaint();
		// Only the button shares something, never a click that just hit the card.
		let answer = match clicked {
			Some(Click::Accept) => Some(true),
			Some(Click::Decline) => Some(false),
			Some(Click::Card) | None => None,
		};
		if let Some(yes) = answer.filter(|_| notice.gone.is_none()) {
			self.stream_ask.incoming = None;
			self.stream_ask.requests.push(Request::Answer(yes));
		}
	}
}

/// Three closed windows a row.
const COLUMNS: usize = 3;
const GUTTER: f32 = 14.0;
/// Of a closed window; its name stands below.
const SHAPE: f32 = 9.0 / 16.0;
const NAME_HEIGHT: f32 = 30.0;

fn tile_size(ui: &egui::Ui) -> egui::Vec2 {
	let width = (ui.available_width() - GUTTER * (COLUMNS - 1) as f32) / COLUMNS as f32;
	egui::vec2(width, (width * SHAPE).round() + NAME_HEIGHT)
}

/// What they have open, as closed windows with a name. Returns the one clicked.
fn choice(ui: &mut egui::Ui, offers: &[Offer]) -> Option<usize> {
	if offers.is_empty() {
		design::empty_state(
			ui,
			Icon::Window,
			"Nothing is open",
			"Refresh once they opened something.",
		);
		return None;
	}
	let size = tile_size(ui);
	let mut clicked = None;
	ui.spacing_mut().item_spacing = egui::vec2(GUTTER, 8.0);
	for (row, some) in offers.chunks(COLUMNS).enumerate() {
		ui.horizontal(|ui| {
			for (column, offer) in some.iter().enumerate() {
				let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
				response.widget_info(|| {
					egui::WidgetInfo::labeled(egui::Role::Button, true, &offer.name)
				});
				closed_window(ui, rect, Some(offer), design::hover_motion(ui, &response));
				if response
					.on_hover_cursor(egui::CursorIcon::PointingHand)
					.clicked()
				{
					clicked = Some(row * COLUMNS + column);
				}
			}
		});
	}
	clicked
}

/// The same while their Leech has not answered yet, brightening one after the other.
fn closed_tiles(ui: &mut egui::Ui, elapsed: f32) {
	let size = tile_size(ui);
	ui.spacing_mut().item_spacing.x = GUTTER;
	ui.horizontal(|ui| {
		for column in 0..COLUMNS {
			let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
			let wave = (elapsed * 3.2 - column as f32 * 0.9).sin() * 0.5 + 0.5;
			closed_window(ui, rect, None, 0.45 * wave);
		}
	});
}

/// A window with its blinds down: light behind them, and nothing to see. `open` (0 to 1) turns
/// the slats a little.
fn closed_window(ui: &egui::Ui, rect: egui::Rect, offer: Option<&Offer>, open: f32) {
	let colors = design::palette(ui);
	let glass = egui::Rect::from_min_max(
		rect.min,
		egui::pos2(rect.right(), rect.bottom() - NAME_HEIGHT),
	);
	let painter = ui.painter().with_clip_rect(glass.intersect(ui.clip_rect()));
	let night = egui::Color32::from_rgb(13, 13, 17);
	painter.rect_filled(
		glass,
		10,
		night.lerp_to_gamma(colors.accent, 0.10 + 0.5 * open),
	);
	let slats = 9;
	let step = glass.height() / slats as f32;
	let slat = egui::Color32::from_rgb(38, 38, 46);
	for index in 0..slats {
		let top = glass.top() + step * index as f32;
		// Turned, a slat covers less of the light behind it.
		let covers = step * (0.93 - 0.42 * open);
		let mut mesh = egui::Mesh::default();
		let blind = egui::Rect::from_min_size(
			egui::pos2(glass.left(), top + (step - covers) * 0.5),
			egui::vec2(glass.width(), covers),
		);
		let shade = slat.lerp_to_gamma(night, 0.72);
		for (at, color) in [
			(blind.left_top(), slat),
			(blind.right_top(), slat),
			(blind.right_bottom(), shade),
			(blind.left_bottom(), shade),
		] {
			mesh.colored_vertex(at, color);
		}
		mesh.add_triangle(0, 1, 2);
		mesh.add_triangle(0, 2, 3);
		painter.add(mesh);
	}
	// The slats' square ends give way to the round corners.
	for (corner, inward) in [
		(glass.left_top(), egui::vec2(1.0, 1.0)),
		(glass.right_top(), egui::vec2(-1.0, 1.0)),
		(glass.right_bottom(), egui::vec2(-1.0, -1.0)),
		(glass.left_bottom(), egui::vec2(1.0, -1.0)),
	] {
		design::paint_corner_notch(&painter, corner, inward, 10.0, colors.chat.to_opaque());
	}
	painter.rect_stroke(
		glass,
		10,
		egui::Stroke::new(
			1.0 + 0.5 * open,
			colors.border.lerp_to_gamma(colors.accent, open),
		),
		egui::StrokeKind::Inside,
	);
	let Some(offer) = offer else { return };
	// The app's initial on a plate, or a screen.
	let plate = egui::Rect::from_center_size(glass.center(), egui::Vec2::splat(38.0));
	painter.rect(
		plate,
		11,
		night.lerp_to_gamma(colors.raised.to_opaque(), 0.55),
		egui::Stroke::new(1.0, colors.border.lerp_to_gamma(colors.accent, open)),
		egui::StrokeKind::Inside,
	);
	let ink = egui::Color32::from_gray(235);
	if offer.screen {
		crate::icons::paint(
			&painter,
			Icon::ScreenShare,
			egui::Rect::from_center_size(plate.center(), egui::Vec2::splat(20.0)),
			ink,
		);
	} else {
		painter.text(
			plate.center(),
			egui::Align2::CENTER_CENTER,
			initial(&offer.name),
			egui::FontId::new(17.0, design::semibold_family(ui.ctx())),
			ink,
		);
	}
	let name = design::medium(ui, offer.name.as_str(), 13.0)
		.color(colors.text.lerp_to_gamma(colors.text_strong, open));
	let name = egui::WidgetText::from(name).into_galley(
		ui,
		Some(egui::TextWrapMode::Truncate),
		glass.width() - 8.0,
		egui::TextStyle::Body,
	);
	ui.painter().galley(
		egui::pos2(
			glass.center().x - name.size().x * 0.5,
			glass.bottom() + (NAME_HEIGHT - name.size().y) * 0.5,
		),
		name,
		colors.text,
	);
}

fn sound_switch(ui: &mut egui::Ui, sound: &mut bool) {
	ui.allocate_ui_with_layout(
		egui::vec2(176.0, design::BUTTON_HEIGHT),
		egui::Layout::left_to_right(egui::Align::Center),
		|ui| design::switch(ui, "With sound", None, sound),
	);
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
		assert!(matches!(ask.requests[..], [Request::List(Id(7))]));
		assert!(ask.expire().is_none());
		// Choosing takes as long as it takes; the other one does not know of it.
		let later = |ask: &mut StreamAsk, step: Step, seconds: f64| {
			let waiting = ask.waiting.as_mut().unwrap();
			waiting.go(step);
			waiting.since -= seconds;
		};
		later(&mut ask, Step::Choosing(Vec::new()), 9_000.0);
		assert!(ask.expire().is_none());
		later(&mut ask, Step::Asking("Chess".into()), ANSWER_SECS - 1.0);
		assert!(ask.expire().is_none());
		for (step, seconds, text) in [
			(
				Step::Listing,
				LIST_SECS,
				"Robin's Leech did not answer. It may need the newest version",
			),
			(
				Step::Asking("Chess".into()),
				ANSWER_SECS,
				"Robin did not answer",
			),
			(
				Step::Starting("Chess".into()),
				START_SECS,
				"Robin's stream did not start",
			),
		] {
			ask.ask(Id(7), "Robin".into());
			ask.requests.clear();
			later(&mut ask, step, seconds + 1.0);
			assert_eq!(ask.expire().unwrap(), text);
			assert!(ask.waiting.is_none());
			let told = seconds != LIST_SECS;
			assert!(matches!(ask.requests[..], [Request::Cancel { told: said }] if said == told));
		}
		ask.requests.clear();
		ask.incoming = Some(Incoming {
			peer: Id(8),
			name: "Kim".into(),
			since: clock() - NOTICE_SECS - 1.0,
			what: "Chess".into(),
			title: String::new(),
			sound: true,
		});
		assert_eq!(ask.expire().unwrap(), "Kim asked to see Chess");
		assert!(ask.incoming.is_none());
		assert!(matches!(ask.requests[..], [Request::Unanswered]));
	}
}
