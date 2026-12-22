//! Presses every control a screen shows and reports the ones after which nothing changed.
//!
//! Each control is pressed in its own replay of the screen, next to an identical replay where the
//! pointer only rests on it: whatever hovering and time do is the same in both, so a difference
//! is the click's doing.
use crate::MessagingUi;
use client_core::State;
use egui::{PointerButton, Pos2, Rect, Shape};
use std::hash::{DefaultHasher, Hash, Hasher};

/// Pointer moves, then a press and a release.
#[derive(Clone, Debug)]
struct Click {
	label: String,
	at: Pos2,
	button: PointerButton,
}

#[derive(Clone, Debug, PartialEq)]
struct Control {
	label: String,
	role: String,
	rect: Rect,
}

struct Seen {
	controls: Vec<Control>,
	/// Commands, copied text, links, window requests and the painted picture.
	picture: u64,
	acted: bool,
	/// Every text painted, for the checks of single controls.
	text: String,
	view: MessagingUi,
	state: State,
}

type Scene<'a> = &'a dyn Fn(&egui::Context) -> (MessagingUi, State);

const SCREEN: egui::Vec2 = egui::vec2(1280.0, 1400.0);
/// Below everything that reacts to the pointer.
const AWAY: Pos2 = egui::pos2(640.0, 1398.0);

fn ink(shape: &Shape, hash: &mut DefaultHasher, all: &mut String) {
	let number = |value: f32| (value * 4.0).round() as i64;
	let point = |hash: &mut DefaultHasher, at: Pos2| {
		(number(at.x), number(at.y)).hash(hash);
	};
	match shape {
		Shape::Vec(shapes) => shapes.iter().for_each(|shape| ink(shape, hash, all)),
		// A running call clock ticks between the two replays.
		Shape::Text(text)
			if text.galley.job.text.contains(':')
				&& text
					.galley
					.job
					.text
					.bytes()
					.all(|b| b.is_ascii_digit() || b == b':') => {}
		Shape::Text(text) => {
			all.push_str(&text.galley.job.text);
			all.push('\n');
			text.galley.job.text.hash(hash);
			text.override_text_color.hash(hash);
			point(hash, text.pos);
		}
		Shape::Rect(rect) => {
			point(hash, rect.rect.min);
			point(hash, rect.rect.max);
			(rect.fill, rect.stroke.color).hash(hash);
		}
		Shape::Mesh(mesh) => {
			mesh.vertices.len().hash(hash);
			for vertex in mesh.vertices.iter().step_by(7) {
				point(hash, vertex.pos);
				vertex.color.hash(hash);
			}
		}
		Shape::Noop => {}
		other => {
			let area = other.visual_bounding_rect();
			point(hash, area.min);
			point(hash, area.max);
		}
	}
}

/// Replays `clicks`; the last one only hovers when `press_last` is false.
fn replay(scene: Scene<'_>, clicks: &[Click], press_last: bool) -> Seen {
	let ctx = egui::Context::default();
	ctx.enable_accesskit();
	crate::design::apply(&ctx);
	let (mut view, mut state) = scene(&ctx);
	let mut time = 0.0;
	let mut acted = false;
	let mut frame = |events: Vec<egui::Event>, step: f64, acted: &mut bool| {
		time += step;
		let mut commands = Vec::new();
		let output = ctx.run_ui(
			egui::RawInput {
				screen_rect: Some(Rect::from_min_size(Pos2::ZERO, SCREEN)),
				time: Some(time),
				focused: true,
				events,
				..Default::default()
			},
			|ui| commands.extend(view.show(ui, &mut state)),
		);
		*acted |= !commands.is_empty()
			|| !output.platform_output.commands.is_empty()
			|| output
				.viewport_output
				.values()
				.any(|viewport| !viewport.commands.is_empty());
		output
	};
	for _ in 0..4 {
		frame(vec![], 0.3, &mut acted).drop_without_applying_deltas();
	}
	acted = false;
	let mut from = AWAY;
	for (index, click) in clicks.iter().enumerate() {
		for step in 1..=4 {
			let at = from + (click.at - from) * (step as f32 / 4.0);
			frame(vec![egui::Event::PointerMoved(at)], 0.03, &mut acted)
				.drop_without_applying_deltas();
		}
		from = click.at;
		frame(vec![], 0.7, &mut acted).drop_without_applying_deltas();
		acted = false;
		let press = press_last || index + 1 < clicks.len();
		for pressed in [true, false] {
			let events = if press {
				vec![egui::Event::PointerButton {
					pos: click.at,
					button: click.button,
					pressed,
					modifiers: egui::Modifiers::NONE,
				}]
			} else {
				vec![]
			};
			frame(events, 0.05, &mut acted).drop_without_applying_deltas();
		}
		for _ in 0..3 {
			frame(vec![], 0.4, &mut acted).drop_without_applying_deltas();
		}
	}
	let output = frame(vec![], 0.4, &mut acted);
	let screen = Rect::from_min_size(Pos2::ZERO, SCREEN);
	// What of each control can be pressed: the rest is scrolled out of sight or covered.
	let visible: std::collections::HashMap<u64, (egui::LayerId, Rect)> = ctx.viewport(|viewport| {
		viewport
			.prev_pass
			.widgets
			.layers()
			.flat_map(|(_, widgets)| widgets)
			.map(|widget| (widget.id.value(), (widget.layer_id, widget.interact_rect)))
			.collect()
	});
	let mut controls = Vec::new();
	if let Some(update) = &output.platform_output.accesskit_update {
		for (id, node) in &update.nodes {
			let Some((layer, rect)) = visible.get(&id.0) else {
				continue;
			};
			let rect = rect.intersect(screen);
			if ctx.layer_id_at(rect.center()) != Some(*layer) {
				continue;
			}
			if node.is_disabled()
				|| !node.supports_action(egui::accesskit::Action::Click)
				// Dragged, or only taking the keyboard.
				|| matches!(
					node.role(),
					egui::accesskit::Role::Splitter
						| egui::accesskit::Role::ScrollBar
						| egui::accesskit::Role::TextInput
						| egui::accesskit::Role::MultilineTextInput
				)
				|| rect.width() < 4.0
				|| rect.height() < 4.0
			{
				continue;
			}
			let control = Control {
				label: node
					.label()
					.or_else(|| node.value())
					.unwrap_or_default()
					.chars()
					.take(70)
					.collect(),
				role: format!("{:?}", node.role()),
				rect,
			};
			if !controls.contains(&control) {
				controls.push(control);
			}
		}
	}
	output.drop_without_applying_deltas();
	// Compared with the pointer away and nothing focused: a press also hides the tooltip and
	// takes the keyboard from the message box, which is not what the control is for.
	if let Some(focused) = ctx.memory(|memory| memory.focused()) {
		ctx.memory_mut(|memory| memory.surrender_focus(focused));
	}
	for _ in 0..3 {
		frame(vec![egui::Event::PointerMoved(AWAY)], 0.4, &mut acted)
			.drop_without_applying_deltas();
	}
	let output = frame(vec![], 0.4, &mut acted);
	let mut hash = DefaultHasher::new();
	let mut text = String::new();
	for clipped in &output.shapes {
		ink(&clipped.shape, &mut hash, &mut text);
	}
	output.drop_without_applying_deltas();
	Seen {
		controls,
		picture: hash.finish(),
		acted,
		text,
		view,
		state,
	}
}

/// Presses everything on the scene and, `depth` deep, on what those presses opened.
fn walk(
	scene: Scene<'_>,
	path: &[Click],
	known: &[Control],
	depth: usize,
	visited: &mut std::collections::BTreeSet<String>,
	out: &mut Vec<String>,
) {
	let base = replay(scene, path, true);
	let fresh: Vec<&Control> = base
		.controls
		.iter()
		.filter(|control| {
			!known
				.iter()
				.any(|old| old.label == control.label && old.role == control.role)
		})
		.collect();
	// The same menu on every row of a list is walked once.
	let signature = fresh
		.iter()
		.map(|control| format!("{}|{}", control.role, control.label))
		.collect::<Vec<_>>()
		.join("\n");
	if fresh.is_empty() || (!path.is_empty() && !visited.insert(signature)) {
		return;
	}
	let trail = path
		.iter()
		.map(|click| format!("{:?} {}", click.button, click.label))
		.collect::<Vec<_>>()
		.join(" > ");
	// Buttons that only show while the pointer rests on their row join the list.
	let name = |control: &Control| (control.role.clone(), control.label.clone());
	let mut listed: Vec<(String, String)> = known.iter().map(name).collect();
	let mut queue = std::collections::VecDeque::new();
	// One of each: the avatar of the same person on every message is the same button.
	for control in fresh {
		if !listed.contains(&name(control)) {
			listed.push(name(control));
			queue.push_back(control.clone());
		}
	}
	while let Some(control) = queue.pop_front() {
		for button in [PointerButton::Primary, PointerButton::Secondary] {
			// A secondary click only matters for the menu it opens.
			if button == PointerButton::Secondary && depth < 2 {
				continue;
			}
			let mut clicks = path.to_vec();
			clicks.push(Click {
				label: control.label.clone(),
				at: control.rect.center(),
				button,
			});
			let hovered = replay(scene, &clicks, false);
			if button == PointerButton::Primary {
				for shown in &hovered.controls {
					if !listed.contains(&name(shown)) {
						listed.push(name(shown));
						queue.push_back(shown.clone());
					}
				}
			}
			let clicked = replay(scene, &clicks, true);
			let changed = clicked.picture != hovered.picture;
			if button == PointerButton::Primary && !changed && !clicked.acted {
				out.push(format!(
					"[{trail}] {} \"{}\" at {:.0},{:.0}",
					control.role,
					control.label,
					control.rect.center().x,
					control.rect.center().y
				));
			}
			if changed && depth > 1 {
				let mut known = known.to_vec();
				known.extend(base.controls.iter().cloned());
				walk(scene, &clicks, &known, depth - 1, visited, out);
			}
		}
	}
}

/// The offline account as if Discord were connected, owning its servers.
fn online(mut state: State) -> State {
	let mut permissions = test_support::permission_snapshot(&state);
	for guild in &mut permissions.guilds {
		guild.owner = state.user.as_ref().map(|user| user.id);
	}
	state.permissions.replace(permissions).unwrap();
	state.demo = false;
	state.gateway_connected = true;
	state.auth = client_core::auth::AuthState::Authenticated;
	state
}
fn english() -> MessagingUi {
	MessagingUi {
		language: crate::i18n::Language::English,
		voice_available: true,
		..Default::default()
	}
}

const SCENES: [&str; 47] = [
	"server",
	"direct",
	"group",
	"friends:online",
	"friends:all",
	"friends:pending",
	"friends:blocked",
	"friends:add",
	"voice",
	"call",
	"forum",
	"threads",
	"pins",
	"search",
	"emoji",
	"gif",
	"sticker",
	"profile",
	"popout",
	"account",
	"status",
	"join",
	"audio",
	"video",
	"settings:account",
	"settings:profile",
	"settings:general",
	"settings:appearance",
	"settings:chat",
	"settings:messag",
	"settings:notif",
	"settings:activity",
	"settings:voice",
	"settings:keybinds",
	"settings:storage",
	"settings:updates",
	"settings:themes",
	"settings:extensions",
	"guild:overview",
	"guild:roles",
	"guild:role-editor",
	"guild:emoji",
	"guild:stickers",
	"guild:members",
	"guild:invites",
	"guild:integrations",
	"guild:audit-log",
];

fn scene(name: &str) -> (MessagingUi, State) {
	use test_support as demo;
	let mut view = english();
	let (kind, page) = name.split_once(':').unwrap_or((name, ""));
	let mut state = online(match kind {
		"direct" | "friends" => demo::friends_demo_state(),
		"voice" => demo::voice_demo_state(),
		"call" => demo::call_demo_state(),
		"audio" => demo::audio_demo_state(),
		"video" => demo::video_demo_state(),
		_ => demo::chat_demo_state(),
	});
	let select = |state: &mut State, wanted: &dyn Fn(&model::Channel) -> bool| {
		let found = state
			.channels
			.iter()
			.find(|channel| wanted(channel))
			.unwrap()
			.id;
		let _ = state.select(found);
		if state.channel(found).unwrap().kind != 15 {
			demo::load_page(state, None);
		}
	};
	let guild = state
		.selected
		.and_then(|id| state.channel(id))
		.and_then(|channel| channel.guild);
	let user = state
		.channels
		.iter()
		.find_map(|channel| channel.recipients.first().cloned());
	match kind {
		"direct" => select(&mut state, &|channel| channel.kind == 1),
		"group" => select(&mut state, &|channel| channel.kind == 3),
		"friends" => {
			state.selected = None;
			view.preview_friends_tab(page);
		}
		"forum" => select(&mut state, &|channel| channel.kind == 15),
		"threads" => view.preview_threads(state.selected.unwrap()),
		"pins" => view.preview_pins(),
		"search" => view.preview_search("synthetic"),
		"emoji" => view.preview_emoji_picker(),
		"gif" => view.preview_gif_picker(""),
		"sticker" => view.preview_sticker_picker(),
		"profile" => view.preview_full_profile(user.unwrap()),
		"popout" => view.preview_profile_popout(user.unwrap()),
		"account" => view.preview_account_menu(state.generation),
		"status" => view.preview_custom_status(state.generation),
		"join" => view.preview_join_server(state.generation),
		"settings" => view.preview_settings(page),
		"guild" if page == "overview" => {
			let _ = view.preview_server_settings(&mut state, guild.unwrap());
		}
		"guild" => {
			let _ = view.preview_server_admin(&mut state, guild.unwrap(), page);
		}
		_ => {}
	}
	(view, state)
}

/// The control named `label` while the pointer rests at `over`.
fn control(scene: Scene<'_>, path: &[Click], over: Pos2, label: &str) -> Control {
	let mut path = path.to_vec();
	path.push(click(over));
	let seen = replay(scene, &path, false);
	seen.controls
		.iter()
		.find(|control| control.label == label)
		.unwrap_or_else(|| {
			let labels: Vec<_> = seen.controls.iter().map(|c| c.label.as_str()).collect();
			panic!("no {label:?} among {labels:?}")
		})
		.clone()
}
fn click(at: Pos2) -> Click {
	Click {
		label: String::new(),
		at,
		button: PointerButton::Primary,
	}
}

/// Presses `labels` one after the other, each where it is once the ones before were pressed.
fn press(scene: Scene<'_>, labels: &[&str]) -> Seen {
	let mut path = Vec::new();
	for label in labels {
		let at = path.last().map_or(AWAY, |last: &Click| last.at);
		path.push(click(control(scene, &path, at, label).rect.center()));
	}
	replay(scene, &path, true)
}

#[test]
fn inviting_from_a_voice_channel_row_opens_the_invite() {
	let play = |_: &egui::Context| scene("server");
	let row = control(&play, &[], AWAY, "hangout voice channel");
	let invite = control(&play, &[], row.rect.center(), "Invite to Channel");
	let opened = replay(&play, &[click(invite.rect.center())], true);
	assert!(opened.text.contains("Invite"), "{}", opened.text);
}

#[test]
fn the_member_list_button_takes_the_place_of_search_results() {
	let play = |_: &egui::Context| scene("search");
	let shown = press(&play, &["Show member list"]);
	assert!(!shown.view.search.open);
	assert!(shown.view.reading_preferences.show_members);
	assert!(shown.state.members.is_some(), "the list is asked for");
}

#[test]
fn a_refused_click_says_why() {
	// The offline call has no session, so nothing can be watched in it.
	let refused = press(&|_: &egui::Context| scene("voice"), &["Watch Stream"]);
	assert!(
		refused
			.text
			.contains("This stream is not available right now"),
		"{}",
		refused.text
	);
}

#[test]
#[ignore = "minutes long; lists controls that do nothing"]
fn explore() {
	let which = std::env::var("SCENE").unwrap_or_default();
	let depth = std::env::var("DEPTH").map_or(1, |depth| depth.parse().unwrap());
	let scenes: Vec<&str> = SCENES
		.into_iter()
		.filter(|name| which.is_empty() || which.split(',').any(|only| name.starts_with(only)))
		.collect();
	let next = std::sync::atomic::AtomicUsize::new(0);
	std::thread::scope(|scope| {
		for _ in 0..4 {
			scope.spawn(|| {
				while let Some(name) =
					scenes.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
				{
					let started = std::time::Instant::now();
					let result = std::panic::catch_unwind(|| {
						let play = |_: &egui::Context| scene(name);
						let base = replay(&play, &[], true);
						let mut out = Vec::new();
						walk(&play, &[], &[], depth, &mut Default::default(), &mut out);
						(base.controls.len(), out)
					});
					let Ok((controls, out)) = result else {
						println!("FAILED {name}");
						continue;
					};
					println!("SCENE {name}: {controls} controls, {:?}", started.elapsed());
					for line in out {
						println!("DEAD {name}: {line}");
					}
				}
			});
		}
	});
}
