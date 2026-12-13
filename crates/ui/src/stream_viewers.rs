//! Who watches this device's screen share, shown over the game: their avatars in a column at the
//! left edge for as long as they watch, and a short notice at the top when someone comes or goes.
//! Both are overlay windows that take no clicks and stay out of the stream itself.
use crate::{design, overlay, remote::avatar};
use model::Id;
use std::collections::VecDeque;

pub(crate) const FACES_TITLE: &str = "Leech stream viewers";
pub(crate) const NEWS_TITLE: &str = "Leech stream notice";

/// Faces in the column; a count stands for the rest.
const FACES: usize = 8;
const FACE: f32 = 40.0;
const STEP: f32 = FACE + 10.0;
const COLUMN: f32 = 64.0;
/// How long a face slides in or out.
const MOVE: f64 = 0.28;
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
	faces: Vec<Face>,
	news: VecDeque<News>,
}

impl StreamViewers {
	/// Something shows, or will with the next frame.
	pub fn shows_windows(&self) -> bool {
		!(self.watching.is_empty() && self.faces.is_empty() && self.news.is_empty())
	}

	/// Brings the column and the notices in line with who watches. `person` finds the profile of
	/// someone in the call. `live` is whether the share runs and they should show: the end of
	/// it clears the column without a word about everyone leaving.
	fn follow(&mut self, now: f64, live: bool, person: impl Fn(Id) -> Option<model::User>) {
		if !live {
			self.news.clear();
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
				};
				self.news.push_back(News::new(&face, true));
				self.faces.push(face);
			}
			for face in &mut self.faces {
				if face.left.is_none() && !self.watching.contains(&face.user) {
					face.left = Some(now);
					self.news.push_back(News::new(face, false));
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
		let avatars = &mut self.avatars;
		if !viewers.faces.is_empty() {
			let size = egui::vec2(COLUMN, STEP * (FACES + 1) as f32 + 16.0);
			let place = egui::Rect::from_min_size(
				monitor.left_center() - egui::vec2(0.0, size.y * 0.5),
				size,
			);
			let faces = &mut viewers.faces;
			overlay::window(ctx, FACES_TITLE, place, |ui| {
				column(ui, avatars, faces, state.demo, now);
			});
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
				notice(ui, avatars, news, state.demo, now, stay);
			});
			ctx.request_repaint();
		}
		if viewers
			.faces
			.iter()
			.any(|face| face.left.is_some() || now - face.since < MOVE * 2.0)
		{
			ctx.request_repaint();
		}
	}
}

/// The avatars one under the other, centred, each sliding in from the edge.
fn column(
	ui: &mut egui::Ui,
	avatars: &mut crate::avatars::Avatars,
	faces: &mut [Face],
	demo: bool,
	now: f64,
) {
	let full = ui.max_rect();
	let staying = faces.iter().filter(|face| face.left.is_none()).count();
	// With one too many the last place holds the count.
	let shown = if staying > FACES { FACES - 1 } else { staying };
	let places = shown + usize::from(staying > FACES);
	let top = full.center().y - STEP * places as f32 * 0.5 + STEP * 0.5;
	let follow = 1.0 - (-ui.input(|input| input.stable_dt.min(0.1)) * 14.0).exp();
	let mut place = 0;
	for face in faces.iter_mut() {
		let target = top + STEP * place as f32;
		if face.left.is_none() {
			place += 1;
			if place > shown {
				face.y = None;
				continue;
			}
			let y = face.y.get_or_insert(target);
			*y += (target - *y) * follow;
			if (target - *y).abs() > 0.5 {
				ui.ctx().request_repaint();
			}
		}
		let Some(y) = face.y else {
			continue;
		};
		let presence = presence(face, now);
		let center = egui::pos2(
			full.left() + 10.0 + FACE * 0.5 - (1.0 - presence) * (FACE + 12.0),
			y,
		);
		let rect = egui::Rect::from_center_size(center, egui::Vec2::splat(FACE));
		ui.painter().circle_filled(
			center,
			FACE * 0.5 + 3.0,
			egui::Color32::from_black_alpha((150.0 * presence) as u8),
		);
		let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect));
		child.set_opacity(presence * 0.95);
		avatar(
			&mut child,
			avatars,
			face.person.as_ref(),
			demo,
			&face.name,
			FACE,
		);
	}
	if staying > FACES {
		let center = egui::pos2(full.left() + 10.0 + FACE * 0.5, top + STEP * shown as f32);
		ui.painter()
			.circle_filled(center, FACE * 0.5, egui::Color32::from_black_alpha(190));
		ui.painter().text(
			center,
			egui::Align2::CENTER_CENTER,
			format!("+{}", staying - shown),
			egui::FontId::new(13.0, design::semibold_family(ui.ctx())),
			egui::Color32::WHITE,
		);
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
