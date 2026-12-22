//! See-through windows over everything on the desktop: they show something and never take the
//! keyboard or a place in the taskbar. The desktop finishes them by their titles.

/// The monitors the overlays go on, in points, as the desktop last saw them.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Monitors {
	/// The one Windows starts on, where games usually run.
	pub primary: egui::Rect,
	/// The one the main window is on.
	pub current: egui::Rect,
}

impl Default for Monitors {
	fn default() -> Self {
		let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1920.0, 1080.0));
		Self {
			primary: screen,
			current: screen,
		}
	}
}

/// Shows `add` in a window of its own, from the second frame on. eframe panics when a window
/// has to be made and filled at once while the main one is minimized or hidden, which is when
/// most of these come up. So the first call only has it made, unseen and without its title.
pub(crate) fn viewport<R>(
	ctx: &egui::Context,
	id: egui::ViewportId,
	mut builder: egui::ViewportBuilder,
	mut add: impl FnMut(&mut egui::Ui) -> R,
) -> Option<R> {
	if !ctx.embed_viewports() && !ctx.input(|input| input.raw.viewports.contains_key(&id)) {
		builder.title = None;
		ctx.show_viewport_deferred(id, builder.with_visible(false), |_, _| {});
		ctx.request_repaint();
		return None;
	}
	builder.visible.get_or_insert(true);
	Some(ctx.show_viewport_immediate(id, builder, |ui, _| add(ui)))
}

/// Shows `add` in the overlay window `title`, at `place` on the desktop. It opens with the first
/// call and closes once a frame goes by without one. Every title is its own window, hidden until
/// the desktop finished it.
pub(crate) fn window<R>(
	ctx: &egui::Context,
	title: &str,
	place: egui::Rect,
	add: impl FnMut(&mut egui::Ui) -> R,
) -> Option<R> {
	let builder = egui::ViewportBuilder::default()
		.with_title(title)
		.with_visible(!cfg!(target_os = "windows"))
		.with_position(place.min)
		.with_inner_size(place.size())
		.with_resizable(false)
		.with_transparent(true)
		.with_decorations(false)
		.with_has_shadow(false)
		.with_taskbar(false)
		.with_active(false)
		.with_window_level(egui::WindowLevel::AlwaysOnTop);
	let id = egui::ViewportId::from_hash_of(("overlay", title));
	viewport(ctx, id, builder, add)
}

/// The other screen growing to fullscreen, which covers [`Monitors::current`] exactly.
pub const OPENING: &str = crate::remote::OPENING_TITLE;
/// Someone asks for remote control. Unlike the others it takes clicks, but not the keyboard.
pub const REQUEST: &str = crate::remote::REQUEST_TITLE;
/// Someone asks this PC to share its screen, the same way.
pub const STREAM_REQUEST: &str = crate::stream_ask::REQUEST_TITLE;
/// Overlays only this PC's own screen shows: they tell a streamer about the stream and must not
/// end up in it.
pub const PRIVATE: [&str; 2] = [FACES, crate::stream_viewers::NEWS_TITLE];
/// The one of them whose faces take clicks.
pub const FACES: &str = crate::stream_viewers::FACES_TITLE;
