//! Bounded screen-share settings.

pub const MAX_SOURCES: usize = 64;
pub const MAX_SOURCE_NAME_BYTES: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceId {
	/// macOS chooses a display/window only after an explicit Share action.
	SystemPicker,
	/// The Linux desktop chooses the source after an explicit Share action.
	Portal,
	/// Explicit whole-desktop capture on a native X11 session, without a portal.
	X11Desktop,
	Display(u64),
	Window(u64),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
	pub id: SourceId,
	pub name: String,
}

#[derive(Clone, Copy, Debug)]
pub struct Settings {
	pub source: SourceId,
	pub width: u32,
	pub height: u32,
	pub fps: u32,
	pub cursor: bool,
	/// Share system audio with the screen; call microphone settings are independent.
	pub audio: bool,
}
impl Settings {
	pub fn valid(self) -> bool {
		!matches!(self.source, SourceId::Display(0) | SourceId::Window(0))
			// Calls offer 480p, 720p and 1080p; remote control sends the display's own size.
			&& self.width.is_multiple_of(2)
			&& self.height.is_multiple_of(2)
			&& (320..=3840).contains(&self.width)
			&& (180..=2160).contains(&self.height)
			&& matches!(self.fps, 15 | 30 | 60 | 120)
	}

	pub fn bit_rate(self) -> u32 {
		let base = match (self.width, self.height) {
			(854, 480) => 2_000_000,
			(1920, 1080) => 8_000_000,
			_ => 4_000_000,
		};
		// Hardware encoders run without B-frames or lookahead for low latency, so a moving game
		// at 1080p60 needs about 12 Mbps to stay sharp. Congestion control lowers it on slower
		// links, and viewers repair the odd lost packet.
		match self.fps {
			// Only remote control, straight between two PCs: half the time per picture, and
			// somewhat more bits so each stays as sharp.
			120 => base * 2,
			60 => (base * 2).min(12_000_000),
			_ => base,
		}
	}
}
