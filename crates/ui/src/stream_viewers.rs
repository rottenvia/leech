//! Who watches this device's screen share, shown over the game: their avatars in a column at the
//! left edge for as long as they watch, and a short notice at the top when someone comes or goes.
//! A face whose owner only listens turns grey. Holding one down puts it away until the share
//! ends; a slim handle at the edge brings it back. Both are overlay windows that stay out of the
//! stream itself, and only the faces and handles take clicks.
use crate::{design, overlay, remote::avatar};
use model::Id;
use std::collections::VecDeque;

pub(crate) const FACES_TITLE: &str = "Leech stream viewers";
pub(crate) const NEWS_TITLE: &str = "Leech stream notice";

/// Faces in the column; a count stands for the rest.
const FACES: usize = 8;
const FACE: f32 = 40.0;
const STEP: f32 = FACE + 10.0;
/// The middle of a face, from the edge of the screen.
const FACE_X: f32 = 10.0 + FACE * 0.5;
/// Wide enough for the faces and, beside one under the pointer, its name.
const COLUMN: f32 = 280.0;
/// Handles of put away faces; more come back through the share button's menu.
const HANDLES: usize = 6;
const HANDLE: egui::Vec2 = egui::vec2(3.0, 22.0);
const HANDLE_STEP: f32 = 32.0;
/// How long a face slides in or out.
const MOVE: f64 = 0.28;
/// How long a face is held down before it goes, and how long that takes.
const HOLD: f64 = 0.8;
const PUT_AWAY: f64 = 0.46;
/// How long turning grey takes.
const FADE: f64 = 0.2;
/// How long one notice stays; less while others wait behind it.
const NEWS: f64 = 3.2;
const NEWS_QUEUED: f64 = 1.6;
const NEWS_SIZE: egui::Vec2 = egui::vec2(560.0, 76.0);
/// Notices waiting; with more people than this coming at once the oldest are skipped.
const MAX_NEWS: usize = 8;

/// One person in the column, until their leaving has played.
struct Face {
	user: Id,
	person: Option<model::User>,
	name: String,
	since: f64,
	left: Option<f64>,
	/// Where it stands in the column, following its place smoothly.
	y: Option<f32>,
	/// How far it is held down (1 puts it away) and how grey it is.
	hold: f32,
	grey: f32,
	/// Put away, or brought back, and when.
	moved: Option<(bool, f64)>,
}

struct News {
	person: Option<model::User>,
	name: String,
	joined: bool,
	/// When it came up; `None` while it waits.
	since: Option<f64>,
}

#[derive(Default)]
pub struct StreamViewers {
	/// Who the stream's connection says is watching; the desktop keeps it.
	pub watching: Vec<Id>,
	/// Who of them does not see it now, as their Leech says; the desktop keeps it.
	pub away: Vec<Id>,
	/// Someone came or went since the desktop last looked, and whether they came.
	pub news_for_sound: Option<bool>,
	/// The faces and handles as of the last frame, which take clicks: left, top, right and
	/// bottom in the window's physical pixels.
	pub parts: Vec<[i32; 4]>,
	/// Put away until the share ends, also when they leave and come back.
	hidden: Vec<Id>,
	faces: Vec<Face>,
	news: VecDeque<News>,
	drawn: f64,
	/// The offline preview holds the first face down: too short, long enough, and back again.
	/// Or (`true`) the first two are put away.
	#[cfg(feature = "demo")]
	pub demo_hold: Option<bool>,
}

impl StreamViewers {
	/// Something shows, or will with the next frame.
	pub fn shows_windows(&self) -> bool {
		!(self.watching.is_empty() && self.faces.is_empty() && self.news.is_empty())
	}

	/// Someone who watches is put away.
	pub(crate) fn any_hidden(&self) -> bool {
		self.faces
			.iter()
			.any(|face| face.left.is_none() && self.hidden.contains(&face.user))
	}

	pub(crate) fn show_hidden(&mut self, now: f64) {
		for user in std::mem::take(&mut self.hidden) {
			if let Some(face) = self.faces.iter_mut().find(|face| face.user == user) {
				face.moved = Some((false, now));
			}
		}
	}

	fn hide(&mut self, user: Id, now: f64) {
		if let Some(face) = self.faces.iter_mut().find(|face| face.user == user) {
			face.moved = Some((true, now));
			if !self.hidden.contains(&user) {
				self.hidden.push(user);
			}
		}
	}

	/// Brings the column and the notices in line with who watches. `person` finds the profile of
	/// someone in the call. `live` is whether the share runs and they should show: the end of
	/// it clears the column without a word about everyone leaving.
	fn follow(&mut self, now: f64, live: bool, person: impl Fn(Id) -> Option<model::User>) {
		if !live {
			self.news.clear();
			self.news_for_sound = None;
			self.hidden.clear();
			for face in &mut self.faces {
				face.left.get_or_insert(now);
			}
		}
		if live {
			for &user in &self.watching {
				// Someone back before their face was gone counts as never having left.
				if let Some(face) = self.faces.iter_mut().find(|face| face.user == user) {
					if face.left.take().is_some() {
						face.since = now;
						self.news.push_back(News::new(face, true));
						self.news_for_sound = Some(true);
					}
					continue;
				}
				let person = person(user);
				let face = Face {
					user,
					name: person
						.as_ref()
						.map_or_else(|| "Someone".to_owned(), |person| person.name.clone()),
					person,
					since: now,
					left: None,
					y: None,
					hold: 0.0,
					grey: 0.0,
					// Straight to the handle for someone put away earlier in this share.
					moved: self
						.hidden
						.contains(&user)
						.then_some((true, f64::NEG_INFINITY)),
				};
				self.news.push_back(News::new(&face, true));
				self.news_for_sound = Some(true);
				self.faces.push(face);
			}
			for face in &mut self.faces {
				if face.left.is_none() && !self.watching.contains(&face.user) {
					face.left = Some(now);
					self.news.push_back(News::new(face, false));
					self.news_for_sound = Some(false);
				}
			}
			// The one on screen stays; the oldest ones waiting give way.
			while self.news.len() > MAX_NEWS {
				self.news.remove(1);
			}
		}
		self.faces
			.retain(|face| face.left.is_none_or(|left| now - left < MOVE));
		// The next notice comes up once the last one is done.
		if let Some(first) = self.news.front_mut() {
			first.since.get_or_insert(now);
		}
		let stay = if self.news.len() > 1 {
			NEWS_QUEUED
		} else {
			NEWS
		};
		if self
			.news
			.front()
			.and_then(|news| news.since)
			.is_some_and(|since| now - since >= stay)
		{
			self.news.pop_front();
			if let Some(next) = self.news.front_mut() {
				next.since = Some(now);
			}
		}
	}
}

impl News {
	fn new(face: &Face, joined: bool) -> Self {
		Self {
			person: face.person.clone(),
			name: face.name.clone(),
			joined,
			since: None,
		}
	}
}

/// 0 to 1 and, for someone leaving, back to 0.
fn presence(face: &Face, now: f64) -> f32 {
	let ease =
		|seconds: f64| egui::emath::easing::cubic_out((seconds / MOVE).clamp(0.0, 1.0) as f32);
	let here = ease(now - face.since);
	here * (1.0 - face.left.map_or(0.0, |left| ease(now - left)))
}

/// How far a face is put away: 0 stands in the column, 1 is only its handle. Not eased.
fn put_away(face: &Face, now: f64) -> f32 {
	let Some((hidden, at)) = face.moved else {
		return 0.0;
	};
	let part = ((now - at) / PUT_AWAY).clamp(0.0, 1.0) as f32;
	if hidden { part } else { 1.0 - part }
}

impl crate::MessagingUi {
	/// The overlay windows of this device's own stream. Runs every frame, also while the main
	/// window is minimized or in the tray.
	pub fn show_stream_viewers(&mut self, ctx: &egui::Context, state: &client_core::State) {
		let now = crate::remote::clock();
		let channel = state.voice.active.as_ref().map(|call| call.channel);
		let live = self.screen.live && self.screen.show_viewers;
		self.stream_viewers.follow(now, live, |user| {
			crate::voice::participant_user(state, channel?, user).cloned()
		});
		let monitor = self.monitors.primary;
		let viewers = &mut self.stream_viewers;
		#[cfg(feature = "demo")]
		if let Some(hidden) = viewers.demo_hold {
			let first: Vec<Id> = viewers.faces.iter().take(2).map(|face| face.user).collect();
			if hidden && now > 6.0 && viewers.hidden.is_empty() {
				first.iter().for_each(|user| viewers.hide(*user, now));
			} else if !hidden && now > 11.0 {
				viewers.show_hidden(now);
				viewers.demo_hold = None;
			}
			ctx.request_repaint();
		}
		let avatars = &mut self.avatars;
		viewers.parts.clear();
		if viewers.faces.is_empty() {
			avatars.forget_greys();
		} else {
			let height = STEP * (FACES + 1) as f32 + HANDLE_STEP * HANDLES as f32 + 16.0;
			let size = egui::vec2(COLUMN, height.min(monitor.height()));
			let place = egui::Rect::from_min_size(
				monitor.left_center() - egui::vec2(0.0, size.y * 0.5),
				size,
			);
			let mut change = None;
			overlay::window(ctx, FACES_TITLE, place, |ui| {
				backdrop(ui);
				change = column(ui, avatars, viewers, state.demo, now).or(change);
			});
			match change {
				Some((user, true)) => viewers.hide(user, now),
				Some((user, false)) => {
					viewers.hidden.retain(|hidden| *hidden != user);
					if let Some(face) = viewers.faces.iter_mut().find(|face| face.user == user) {
						face.moved = Some((false, now));
					}
				}
				None => {}
			}
			if change.is_some() {
				ctx.request_repaint();
			}
		}
		if let Some(news) = viewers.news.front() {
			let place = egui::Rect::from_min_size(
				monitor.center_top() - egui::vec2(NEWS_SIZE.x * 0.5, 0.0),
				NEWS_SIZE,
			);
			let stay = if viewers.news.len() > 1 {
				NEWS_QUEUED
			} else {
				NEWS
			};
			overlay::window(ctx, NEWS_TITLE, place, |ui| {
				backdrop(ui);
				notice(ui, avatars, news, state.demo, now, stay);
			});
			ctx.request_repaint();
		}
		let moving = |face: &Face| {
			face.left.is_some()
				|| now - face.since < MOVE * 2.0
				|| face.moved.is_some_and(|(_, at)| now - at < PUT_AWAY * 2.0)
		};
		if viewers.faces.iter().any(moving) {
			ctx.request_repaint();
		}
	}
}

/// `--demo-backdrop=dark` or `=bright`: a game's picture behind the overlay in screenshots,
/// which cannot see through a window.
fn backdrop(ui: &egui::Ui) {
	#[cfg(feature = "demo")]
	if let Some(kind) =
		std::env::args().find_map(|arg| arg.strip_prefix("--demo-backdrop=").map(str::to_owned))
	{
		let (from, to) = if kind == "bright" {
			(
				egui::Color32::from_rgb(244, 238, 222),
				egui::Color32::from_rgb(178, 208, 236),
			)
		} else {
			(
				egui::Color32::from_rgb(14, 17, 16),
				egui::Color32::from_rgb(52, 58, 44),
			)
		};
		let rect = ui.max_rect();
		for row in 0..32 {
			let at = |row: i32| rect.top() + rect.height() * row as f32 / 32.0;
			ui.painter().rect_filled(
				egui::Rect::from_min_max(
					egui::pos2(rect.left(), at(row)),
					egui::pos2(rect.right(), at(row + 1)),
				),
				0,
				from.lerp_to_gamma(to, row as f32 / 31.0),
			);
		}
	}
	#[cfg(not(feature = "demo"))]
	let _ = ui;
}

/// The avatars one under the other, centred, each sliding in from the edge, and handles in the
/// places of those put away. Returns whom to put away (`true`) or bring back.
fn column(
	ui: &mut egui::Ui,
	avatars: &mut crate::avatars::Avatars,
	viewers: &mut StreamViewers,
	demo: bool,
	now: f64,
) -> Option<(Id, bool)> {
	let full = ui.max_rect();
	let hidden = |face: &Face| face.moved.is_some_and(|(hidden, _)| hidden);
	// The others close up once it is on its way out, and make room before it is back.
	let tucked = |face: &Face| hidden(face) && put_away(face, now) > 0.6;
	let staying = viewers
		.faces
		.iter()
		.filter(|face| face.left.is_none() && !tucked(face))
		.count();
	let handles = viewers
		.faces
		.iter()
		.filter(|face| face.left.is_none() && tucked(face))
		.count()
		.min(HANDLES);
	// With one too many the last place holds the count.
	let shown = if staying > FACES { FACES - 1 } else { staying };
	let places = shown + usize::from(staying > FACES);
	let height = STEP * places as f32 + HANDLE_STEP * handles as f32;
	let mut next = full.center().y - height * 0.5;
	let (mut placed, mut handled) = (0, 0);
	let seconds = (now - std::mem::replace(&mut viewers.drawn, now)).clamp(0.0, 0.1);
	let follow = 1.0 - (-seconds as f32 * 14.0).exp();
	let scale = ui.ctx().pixels_per_point();
	let mut change = None;
	let mut hint = None;
	for face in &mut viewers.faces {
		if face.left.is_none() {
			let (count, most, step) = if tucked(face) {
				(&mut handled, HANDLES, HANDLE_STEP)
			} else {
				(&mut placed, shown, STEP)
			};
			*count += 1;
			if *count > most {
				face.y = None;
				continue;
			}
			let target = next + step * 0.5;
			next += step;
			let y = face.y.get_or_insert(target);
			*y += (target - *y) * follow;
			if (target - *y).abs() > 0.1 {
				ui.ctx().request_repaint();
			} else {
				*y = target;
			}
		}
		let Some(y) = face.y else {
			continue;
		};
		// Greyer or less, at the same pace both ways.
		let away = viewers.away.contains(&face.user) && face.left.is_none();
		let step = (seconds / FADE) as f32;
		face.grey = (face.grey + if away { step } else { -step }).clamp(0.0, 1.0);
		if (face.grey > 0.0 && !away) || (face.grey < 1.0 && away) {
			ui.ctx().request_repaint();
		}
		let out = put_away(face, now);
		let presence = presence(face, now);
		let id = egui::Id::unique(("stream-viewer", face.user));
		if out > 0.0 {
			let appears = egui::emath::easing::cubic_out(((out - 0.55) / 0.45).clamp(0.0, 1.0));
			let area = egui::Rect::from_min_max(
				egui::pos2(full.left(), y - HANDLE_STEP * 0.5 + 1.0),
				egui::pos2(full.left() + 16.0, y + HANDLE_STEP * 0.5 - 1.0),
			);
			let ready = hidden(face) && face.left.is_none() && out >= 1.0;
			let response = ui.interact(
				area,
				id.with("handle"),
				if ready {
					egui::Sense::click()
				} else {
					egui::Sense::hover()
				},
			);
			let hovered = response.hovered();
			#[cfg(feature = "demo")]
			let hovered = hovered || viewers.demo_hold == Some(true) && handled == 1 && now > 8.0;
			let hover =
				ui.ctx()
					.animate_bool_with_time(id.with("handle-hover"), ready && hovered, 0.12);
			handle(ui, egui::pos2(full.left(), y), appears * presence, hover);
			if hover > 0.0 {
				hint = Some((y, 20.0, "Show ", face.name.clone(), "", hover));
			}
			if ready {
				viewers.parts.push(pixels(area, full.min, scale));
				if response
					.on_hover_cursor(egui::CursorIcon::PointingHand)
					.clicked()
				{
					change = Some((face.user, false));
				}
			}
		}
		if out >= 1.0 {
			face.hold = 0.0;
			continue;
		}
		// Going, it shrinks into the edge; coming back, it springs out a little too far (6%).
		let (slide, size) = if hidden(face) {
			let gone = egui::emath::easing::cubic_in(((out - 0.12) / 0.88).clamp(0.0, 1.0));
			(gone, 1.0 - 0.6 * gone)
		} else {
			let back = 1.0 - out;
			(
				-out * out * (1.2 - 2.2 * out),
				0.4 + 0.6 * egui::emath::easing::cubic_out(back),
			)
		};
		let center = egui::pos2(
			full.left() + FACE_X - (1.0 - presence) * (FACE + 12.0) - slide * (FACE_X + FACE * 0.5),
			y,
		);
		let still = out == 0.0 && face.left.is_none() && now - face.since > MOVE;
		let area = egui::Rect::from_center_size(center, egui::Vec2::splat(FACE + 6.0));
		let response = ui.interact(
			area,
			id,
			// A press longer than a click still counts, unlike with a click's sense.
			if still {
				egui::Sense::drag()
			} else {
				egui::Sense::hover()
			},
		);
		let hovered = response.hovered();
		#[cfg(feature = "demo")]
		let hovered =
			hovered || viewers.demo_hold == Some(false) && viewers.parts.is_empty() && now > 5.5;
		let hover = ui
			.ctx()
			.animate_bool_with_time(id.with("hover"), still && hovered, 0.12);
		let mut ring = 0.0;
		if still {
			viewers.parts.push(pixels(area, full.min, scale));
			let held = response.is_pointer_button_down_on() && response.contains_pointer();
			#[cfg(feature = "demo")]
			let held = held
				|| viewers.demo_hold == Some(false)
					&& viewers.parts.len() == 1
					&& viewers.hidden.is_empty()
					&& ((6.0..6.6).contains(&now) || now > 8.0);
			face.hold += if held {
				(seconds / HOLD) as f32
			} else {
				-(seconds / 0.2) as f32
			};
			face.hold = face.hold.clamp(0.0, 1.0);
			if held || face.hold > 0.0 {
				ui.ctx().request_repaint();
			}
			if face.hold >= 1.0 {
				change = Some((face.user, true));
			}
			ring = face.hold;
			response.on_hover_cursor(egui::CursorIcon::PointingHand);
		} else if hidden(face) {
			// Closed, it tightens onto the face and goes with it.
			ring = 1.0;
		}
		if hover > 0.0 {
			hint = Some((
				y,
				FACE_X * 2.0 + 4.0,
				"",
				face.name.clone(),
				"  Hold to hide",
				hover,
			));
		}
		let size = size * (1.0 + 0.04 * hover - 0.06 * face.hold);
		paint_face(
			ui,
			avatars,
			face,
			demo,
			center,
			size,
			presence * (1.0 - 0.5 * slide.max(0.0)),
			ring,
			if hidden(face) { out } else { 0.0 },
		);
	}
	if staying > FACES {
		let center = egui::pos2(full.left() + FACE_X, next + STEP * 0.5);
		ui.painter().circle_filled(
			center,
			FACE * 0.5 + 3.0,
			egui::Color32::from_black_alpha(190),
		);
		ui.painter().text(
			center,
			egui::Align2::CENTER_CENTER,
			format!("+{}", staying - shown),
			egui::FontId::new(13.0, design::semibold_family(ui.ctx())),
			egui::Color32::WHITE,
		);
	}
	if let Some((y, x, before, name, after, reveal)) = hint {
		beside(
			ui,
			egui::pos2(full.left() + x, y),
			[before, &name, after],
			reveal,
		);
	}
	change
}

fn pixels(area: egui::Rect, origin: egui::Pos2, scale: f32) -> [i32; 4] {
	let area = area.translate(-origin.to_vec2()) * scale;
	[area.left(), area.top(), area.right(), area.bottom()].map(|side| side.round() as i32)
}

/// One face on its dark plate: grey with "away" on it while its owner does not look, and with
/// the ring that fills while it is held. `closed` runs from 0 to 1 once the ring is full.
#[allow(clippy::too_many_arguments)] // One picture and how it stands right now.
fn paint_face(
	ui: &mut egui::Ui,
	avatars: &mut crate::avatars::Avatars,
	face: &Face,
	demo: bool,
	center: egui::Pos2,
	size: f32,
	opacity: f32,
	ring: f32,
	closed: f32,
) {
	let radius = FACE * 0.5 * size;
	// The plate grows under the ring, so it reads on a bright game too.
	let grown = egui::emath::easing::cubic_out((ring * 5.0).min(1.0)) * (1.0 - closed);
	ui.painter().circle_filled(
		center,
		radius + 3.0 + 3.5 * grown,
		egui::Color32::from_black_alpha((opacity * (150.0 + 60.0 * grown)) as u8),
	);
	let rect = egui::Rect::from_center_size(center, egui::Vec2::splat(radius * 2.0));
	let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect));
	child.set_opacity(opacity * 0.95);
	avatar(
		&mut child,
		avatars,
		face.person.as_ref(),
		demo,
		&face.name,
		radius * 2.0,
	);
	let grey = egui::emath::easing::cubic_in_out(face.grey);
	if let Some(person) = &face.person {
		// Asked for before it is needed: it has to be there the moment they look away.
		avatars.paint_grey(ui, person, rect, demo, opacity * grey);
	}
	if grey > 0.0 {
		// A touch wider than the picture, whose bright edge would shine through at the rim.
		ui.painter().circle_filled(
			center,
			radius + 0.5,
			egui::Color32::from_rgba_unmultiplied(28, 29, 33, (opacity * grey * 150.0) as u8),
		);
		let text = ui.painter().layout_no_wrap(
			"away".to_owned(),
			egui::FontId::new(11.5 * size, design::semibold_family(ui.ctx())),
			egui::Color32::WHITE,
		);
		// Centred by the letters without a tail, which carry the word.
		ui.painter().galley_with_override_text_color(
			center - text.size() * 0.5 - egui::vec2(0.0, 0.5 * size),
			text,
			egui::Color32::WHITE.gamma_multiply(opacity * grey),
		);
	}
	if ring > 0.0 {
		let around = radius + 3.5 - 3.5 * closed;
		let fade = opacity * (ring * 8.0).min(1.0) * (1.0 - closed);
		let at = |part: f32| {
			let angle = std::f32::consts::TAU * (part - 0.25);
			center + around * egui::vec2(angle.cos(), angle.sin())
		};
		let points =
			|part: f32, to: usize| (0..to).map(|step| at(part * step as f32 / 72.0)).collect();
		let whole = |color: egui::Color32| {
			egui::Shape::closed_line(points(1.0, 72), egui::Stroke::new(3.0, color))
		};
		ui.painter()
			.add(whole(egui::Color32::WHITE.gamma_multiply(0.16 * fade)));
		if ring >= 1.0 {
			ui.painter()
				.add(whole(egui::Color32::WHITE.gamma_multiply(fade)));
		} else {
			// It grows out of a point. Solid from the start, so its round ends do not show.
			let width = 3.0 * (ring * 14.0).min(1.0);
			let color = egui::Color32::WHITE.gamma_multiply(opacity);
			ui.painter().add(egui::Shape::line(
				points(ring, 73),
				egui::Stroke::new(width, color),
			));
			for end in [0.0, ring] {
				ui.painter().circle_filled(at(end), width * 0.5, color);
			}
		}
	}
}

/// What is left of a face at the edge: a soft bar that wakes under the pointer.
fn handle(ui: &egui::Ui, edge: egui::Pos2, shown: f32, hover: f32) {
	if shown <= 0.0 {
		return;
	}
	let size = egui::vec2(
		HANDLE.x + 3.0 * hover,
		(HANDLE.y + 4.0 * hover) * (0.3 + 0.7 * shown),
	);
	let bar = egui::Rect::from_min_size(edge + egui::vec2(3.0, -size.y * 0.5), size);
	let rounding = size.x * 0.5;
	ui.painter().rect_filled(
		bar.expand(1.0),
		rounding + 1.0,
		egui::Color32::from_black_alpha((90.0 * shown) as u8),
	);
	ui.painter().rect_filled(
		bar,
		rounding,
		egui::Color32::WHITE.gamma_multiply(shown * (0.5 + 0.45 * hover)),
	);
}

/// A name beside what the pointer is on.
fn beside(ui: &egui::Ui, from: egui::Pos2, words: [&str; 3], reveal: f32) {
	let quiet = egui::Color32::from_gray(170);
	let plain = egui::FontId::proportional(12.5);
	let strong = egui::FontId::new(12.5, design::semibold_family(ui.ctx()));
	let line = |text: &str, font: &egui::FontId, color, width: f32| {
		let mut job =
			egui::text::LayoutJob::simple_singleline(text.to_owned(), font.clone(), color);
		job.wrap.max_width = width;
		job.wrap.max_rows = 1;
		ui.painter().layout_job(job)
	};
	let before = line(words[0], &plain, quiet, f32::INFINITY);
	let after = line(words[2], &plain, quiet, f32::INFINITY);
	let room = ui.max_rect().right() - from.x - 28.0 - before.size().x - after.size().x;
	let name = line(words[1], &strong, egui::Color32::WHITE, room);
	let galleys = [before, name, after];
	let width = galleys.iter().map(|galley| galley.size().x).sum::<f32>() + 22.0;
	let pill = egui::Rect::from_min_size(
		from + egui::vec2(4.0 - 6.0 * (1.0 - reveal), -14.0),
		egui::vec2(width, 28.0),
	);
	let painter = {
		let mut painter = ui.painter().clone();
		painter.multiply_opacity(reveal);
		painter
	};
	painter.rect(
		pill,
		14,
		egui::Color32::from_rgba_unmultiplied(20, 20, 24, 235),
		egui::Stroke::new(1.0, egui::Color32::from_white_alpha(22)),
		egui::StrokeKind::Inside,
	);
	let mut x = pill.left() + 11.0;
	for galley in galleys {
		let size = galley.size();
		painter.galley(egui::pos2(x, pill.center().y - size.y * 0.5), galley, quiet);
		x += size.x;
	}
}

/// "X joined your stream", dropping in from the top edge.
fn notice(
	ui: &mut egui::Ui,
	avatars: &mut crate::avatars::Avatars,
	news: &News,
	demo: bool,
	now: f64,
	stay: f64,
) {
	let full = ui.max_rect();
	let since = now - news.since.unwrap_or(now);
	let ease =
		|seconds: f64| egui::emath::easing::cubic_out((seconds / 0.26).clamp(0.0, 1.0) as f32);
	let presence = ease(since).min(ease(stay - since));
	let colors = design::palette(ui);
	let text = if news.joined {
		"joined your stream"
	} else {
		"left your stream"
	};
	let text = ui.painter().layout_no_wrap(
		text.to_owned(),
		egui::FontId::proportional(14.0),
		egui::Color32::from_gray(205),
	);
	let mut job = egui::text::LayoutJob::simple_singleline(
		news.name.clone(),
		egui::FontId::new(14.0, design::semibold_family(ui.ctx())),
		egui::Color32::WHITE,
	);
	job.wrap.max_rows = 1;
	job.wrap.max_width = full.width() - 40.0 - 76.0 - text.size().x;
	let name = ui.painter().layout_job(job);
	let width = 8.0 + 28.0 + 10.0 + name.size().x + 5.0 + text.size().x + 18.0;
	let pill = egui::Rect::from_center_size(
		egui::pos2(
			full.center().x,
			full.top() + 14.0 + 22.0 - 52.0 * (1.0 - presence),
		),
		egui::vec2(width, 44.0),
	);
	ui.set_opacity(presence);
	ui.painter().rect(
		pill,
		22,
		egui::Color32::from_rgba_unmultiplied(20, 20, 24, 235),
		egui::Stroke::new(1.0, egui::Color32::from_white_alpha(22)),
		egui::StrokeKind::Inside,
	);
	let face = egui::Rect::from_center_size(
		egui::pos2(pill.left() + 8.0 + 14.0, pill.center().y),
		egui::Vec2::splat(28.0),
	);
	let mut child = ui.new_child(egui::UiBuilder::new().max_rect(face));
	avatar(
		&mut child,
		avatars,
		news.person.as_ref(),
		demo,
		&news.name,
		28.0,
	);
	// Green for coming, grey for going, on the avatar's edge like a status dot.
	let dot = face.right_bottom() - egui::vec2(4.0, 4.0);
	ui.painter()
		.circle_filled(dot, 6.0, egui::Color32::from_rgb(20, 20, 24));
	ui.painter().circle_filled(
		dot,
		4.0,
		if news.joined {
			colors.positive
		} else {
			egui::Color32::from_gray(140)
		},
	);
	let mut x = face.right() + 10.0;
	for galley in [name, text] {
		let width = galley.size().x;
		ui.painter().galley(
			egui::pos2(x, pill.center().y - galley.size().y * 0.5),
			galley,
			egui::Color32::WHITE,
		);
		x += width + 5.0;
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn faces(viewers: &StreamViewers) -> Vec<(u64, bool)> {
		viewers
			.faces
			.iter()
			.map(|face| (face.user.0, face.left.is_some()))
			.collect()
	}
	fn news(viewers: &StreamViewers) -> Vec<bool> {
		viewers.news.iter().map(|news| news.joined).collect()
	}

	#[test]
	fn faces_stay_while_they_watch_and_each_change_is_told_once() {
		let mut viewers = StreamViewers::default();
		assert!(!viewers.shows_windows());
		viewers.watching = vec![Id(2), Id(3)];
		assert!(viewers.shows_windows());
		for frame in 0..10 {
			viewers.follow(f64::from(frame) * 0.01, true, |_| None);
		}
		assert_eq!(faces(&viewers), [(2, false), (3, false)]);
		assert_eq!(news(&viewers), [true, true]);
		// Two wait their turn, the first for a shorter time.
		viewers.follow(NEWS_QUEUED + 0.1, true, |_| None);
		assert_eq!(news(&viewers), [true]);
		viewers.follow(10.0, true, |_| None);
		assert!(news(&viewers).is_empty());
		assert_eq!(faces(&viewers).len(), 2);
		viewers.watching = vec![Id(3)];
		viewers.follow(20.0, true, |_| None);
		assert_eq!(faces(&viewers), [(2, true), (3, false)]);
		assert_eq!(news(&viewers), [false]);
		viewers.follow(20.0 + MOVE, true, |_| None);
		assert_eq!(faces(&viewers), [(3, false)]);
	}

	#[test]
	fn someone_put_away_stays_so_until_the_share_ends() {
		let mut viewers = StreamViewers {
			watching: vec![Id(2), Id(3)],
			..Default::default()
		};
		viewers.follow(0.0, true, |_| None);
		assert!(!viewers.any_hidden());
		viewers.hide(Id(2), 1.0);
		assert!(viewers.any_hidden());
		assert_eq!(put_away(&viewers.faces[0], 1.0), 0.0);
		assert_eq!(put_away(&viewers.faces[0], 1.0 + PUT_AWAY), 1.0);
		assert_eq!(put_away(&viewers.faces[1], 9.0), 0.0);
		// They leave and come back: straight to the handle again.
		viewers.watching = vec![Id(3)];
		viewers.follow(3.0, true, |_| None);
		assert!(
			!viewers.any_hidden(),
			"a handle for nobody would do nothing"
		);
		viewers.follow(3.0 + MOVE, true, |_| None);
		viewers.watching = vec![Id(3), Id(2)];
		viewers.follow(4.0, true, |_| None);
		assert_eq!(put_away(&viewers.faces[1], 4.0), 1.0);
		// Back out for everyone, from the menu.
		viewers.show_hidden(5.0);
		assert!(!viewers.any_hidden());
		assert_eq!(put_away(&viewers.faces[1], 5.0 + PUT_AWAY), 0.0);
		// The next share starts with everybody.
		viewers.hide(Id(2), 6.0);
		viewers.follow(7.0, false, |_| None);
		viewers.follow(7.0 + MOVE, false, |_| None);
		viewers.follow(8.0, true, |_| None);
		assert!(!viewers.any_hidden());
		assert_eq!(viewers.faces.len(), 2);
	}

	/// Draws the column with `held` pressed on the first face from `from` to `to` seconds.
	fn draw(held: std::ops::Range<f64>, until: f64) -> StreamViewers {
		let ctx = egui::Context::default();
		let mut avatars = crate::avatars::Avatars::default();
		let mut viewers = StreamViewers {
			watching: vec![Id(2)],
			..Default::default()
		};
		let at = egui::pos2(FACE_X, 100.0);
		let mut down = false;
		let mut now = 0.0;
		while now < until {
			viewers.follow(now, true, |_| None);
			let mut events = vec![egui::Event::PointerMoved(at)];
			if held.contains(&now) != down {
				down = !down;
				events.push(egui::Event::PointerButton {
					pos: at,
					button: egui::PointerButton::Primary,
					pressed: down,
					modifiers: egui::Modifiers::NONE,
				});
			}
			let input = egui::RawInput {
				screen_rect: Some(egui::Rect::from_min_size(
					egui::Pos2::ZERO,
					egui::vec2(COLUMN, 200.0),
				)),
				events,
				..Default::default()
			};
			let mut change = None;
			viewers.parts.clear();
			let mut output = ctx.run_ui(input, |ui| {
				change = column(ui, &mut avatars, &mut viewers, true, now);
			});
			output.textures_delta.clear();
			if let Some((user, hide)) = change {
				assert!(hide);
				viewers.hide(user, now);
			}
			now += 1.0 / 60.0;
		}
		viewers
	}

	#[test]
	fn only_a_face_held_long_enough_goes() {
		let viewers = draw(1.0..1.6, 2.5);
		assert!(!viewers.any_hidden(), "let go early");
		assert_eq!(viewers.faces[0].hold, 0.0);
		assert_eq!(viewers.parts, [[7, 77, 53, 123]]);
		let viewers = draw(1.0..1.95, 2.8);
		assert!(viewers.any_hidden());
		// All that takes clicks now is the handle.
		assert_eq!(viewers.parts, [[0, 85, 16, 115]]);
	}

	#[test]
	fn the_end_of_the_share_clears_everyone_quietly() {
		let mut viewers = StreamViewers {
			watching: vec![Id(2)],
			..Default::default()
		};
		viewers.follow(0.0, true, |_| None);
		viewers.watching.clear();
		viewers.follow(1.0, false, |_| None);
		assert!(news(&viewers).is_empty());
		viewers.follow(1.0 + MOVE, false, |_| None);
		assert!(!viewers.shows_windows());
	}
}
