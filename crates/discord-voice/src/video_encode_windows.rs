//! Bounded Media Foundation hardware H.264 encoder for Windows screen sharing and camera video.
#![allow(unsafe_code)]

use super::{Config, Profile};
use crate::screen::i420_to_nv12;
use std::{
	marker::PhantomData,
	rc::Rc,
	sync::mpsc,
	time::{Duration, Instant},
};
use windows::{
	Win32::Foundation::E_NOTIMPL,
	Win32::{
		Foundation::LUID,
		Graphics::{
			Direct3D11::{ID3D11Device, ID3D11Texture2D},
			Dxgi::IDXGIDevice,
		},
		Media::MediaFoundation::*,
		System::Com::{
			CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
			CoTaskMemFree, CoUninitialize,
		},
		System::Variant::VARIANT,
	},
	core::{IUnknown, Interface, Ref, implement},
};

const UNAVAILABLE: &str = "Windows hardware video encoding is unavailable";
const FAILED: &str = "Windows hardware video encoding failed";

struct Runtime(PhantomData<Rc<()>>);

impl Runtime {
	fn open() -> Result<Self, &'static str> {
		// SAFETY: The screen encoder owns this worker thread and balances both calls in Drop.
		unsafe {
			CoInitializeEx(None, COINIT_MULTITHREADED)
				.ok()
				.map_err(|_| UNAVAILABLE)?;
			if MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).is_err() {
				CoUninitialize();
				return Err(UNAVAILABLE);
			}
		}
		Ok(Self(PhantomData))
	}
}

impl Drop for Runtime {
	fn drop(&mut self) {
		// SAFETY: Balanced with Runtime::open on the same worker thread.
		unsafe {
			let _ = MFShutdown();
			CoUninitialize();
		}
	}
}

pub(crate) struct Encoder {
	/// The transform's friendly name, such as "NVIDIA H.264 Encoder MFT".
	name: String,
	transform: IMFTransform,
	events: IMFMediaEventGenerator,
	/// Receives the transform's events from [`EventSink`]; `waiting` while one is requested.
	sink: IMFAsyncCallback,
	received: mpsc::Receiver<windows::core::Result<u32>>,
	waiting: bool,
	codec: ICodecAPI,
	_activate: Activated,
	_manager: Option<IMFDXGIDeviceManager>,
	_runtime: Runtime,
	frame: i64,
	duration: i64,
	need_input: usize,
	have_output: usize,
	provides_samples: bool,
	max_bytes: usize,
	max_buffer_bytes: usize,
}

struct Activated(IMFActivate);

/// Hands the transform's next event to the encoder thread the moment it arrives. Waiting is
/// then a blocking receive instead of a poll: its 1 ms sleeps grew to whole 15.6 ms timer
/// ticks when the system was busy, twice per picture, which held a share under a game to a
/// few frames a second.
#[implement(IMFAsyncCallback)]
struct EventSink(mpsc::SyncSender<windows::core::Result<u32>>);

impl IMFAsyncCallback_Impl for EventSink_Impl {
	fn GetParameters(&self, _: *mut u32, _: *mut u32) -> windows::core::Result<()> {
		Err(E_NOTIMPL.into())
	}

	fn Invoke(&self, result: Ref<'_, IMFAsyncResult>) -> windows::core::Result<()> {
		// SAFETY: The request's state is the transform's event generator (see `wait_until`).
		let kind = result.ok().and_then(|result| unsafe {
			let events: IMFMediaEventGenerator = result.GetState()?.cast()?;
			let event = events.EndGetEvent(result)?;
			event.GetStatus()?.ok()?;
			event.GetType()
		});
		// At most one request is outstanding, so this never finds the channel full.
		let _ = self.0.try_send(kind);
		Ok(())
	}
}

impl Drop for Activated {
	fn drop(&mut self) {
		// SAFETY: The activation and its object stay on the Media Foundation worker.
		unsafe {
			let _ = self.0.ShutdownObject();
		}
	}
}

/// One NV12 picture at the encoder's size in video memory, made on the capture device.
pub(crate) struct Surface {
	pub texture: ID3D11Texture2D,
	pub device: ID3D11Device,
}

// SAFETY: D3D11 devices and resources are free-threaded; only device contexts are not, and a
// surface carries none.
unsafe impl Send for Surface {}
unsafe impl Sync for Surface {}

impl Encoder {
	/// An encoder fed packed NV12 pictures from system memory.
	pub(crate) fn new(config: Config) -> Result<Self, &'static str> {
		let _enumeration = Runtime::open()?;
		// SAFETY: The activation array is cleared before its CoTaskMem allocation is released.
		Self::first(config, unsafe { hardware_encoders(None)? }, None)
	}

	/// An encoder that reads [`Surface`]s of `device` directly, with no copy through memory.
	pub(crate) fn with_device(config: Config, device: &ID3D11Device) -> Result<Self, &'static str> {
		let _enumeration = Runtime::open()?;
		// SAFETY: The device manager takes its own reference to the device; the token stays
		// private to this encoder.
		unsafe {
			let mut token = 0;
			let mut manager = None;
			MFCreateDXGIDeviceManager(&mut token, &mut manager).map_err(|_| UNAVAILABLE)?;
			let manager = manager.ok_or(UNAVAILABLE)?;
			manager
				.ResetDevice(device, token)
				.map_err(|_| UNAVAILABLE)?;
			// Only the capture GPU's own encoders can read its textures.
			let adapter = device
				.cast::<IDXGIDevice>()
				.and_then(|device| device.GetAdapter())
				.and_then(|adapter| adapter.GetDesc())
				.map_err(|_| UNAVAILABLE)?
				.AdapterLuid;
			Self::first(config, hardware_encoders(Some(adapter))?, Some(manager))
		}
	}

	/// The first encoder in `encoders` that accepts this format. Windows ranks an integrated
	/// GPU's encoder first on hybrid desktops (a Ryzen iGPU beside a GeForce), and that one may
	/// refuse, so every adapter gets a turn before the caller falls back to software.
	fn first(
		config: Config,
		encoders: Vec<IMFActivate>,
		manager: Option<IMFDXGIDeviceManager>,
	) -> Result<Self, &'static str> {
		for activate in encoders {
			// SAFETY: Each attempt holds its own balanced runtime reference on this worker.
			let opened = unsafe {
				Self::open(
					Activated(activate),
					config,
					manager.clone(),
					Runtime::open()?,
				)
			};
			if let Ok(encoder) = opened {
				return Ok(encoder);
			}
		}
		Err(UNAVAILABLE)
	}

	/// Configure one activated hardware transform. `Activated` shuts it down on failure.
	unsafe fn open(
		activate: Activated,
		config: Config,
		manager: Option<IMFDXGIDeviceManager>,
		runtime: Runtime,
	) -> Result<Self, &'static str> {
		// SAFETY: Media Foundation owns returned COM objects on the worker that owns `runtime`.
		unsafe {
			// The activation object can refuse a working encoder: NVIDIA's failed with
			// MF_E_GRL_VERSION_TOO_LOW on a Windows 11 desktop, yet its class creates directly.
			let transform: IMFTransform = activate
				.0
				.ActivateObject()
				.or_else(|_| {
					let class = activate.0.GetGUID(&MFT_TRANSFORM_CLSID_Attribute)?;
					CoCreateInstance(&class, None, CLSCTX_INPROC_SERVER)
				})
				.map_err(|_| UNAVAILABLE)?;
			let attributes = transform.GetAttributes().map_err(|_| UNAVAILABLE)?;
			if attributes.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) == 0 {
				return Err(UNAVAILABLE);
			}
			attributes
				.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
				.map_err(|_| UNAVAILABLE)?;
			if let Some(manager) = &manager {
				transform
					.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
					.map_err(|_| UNAVAILABLE)?;
			}
			let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
			let codec: ICodecAPI = transform.cast().map_err(|_| UNAVAILABLE)?;
			let _ = codec.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
			// Only remote control goes this fast: someone steers by these pictures, so speed
			// comes first (3.9 to 2.7 ms each on an RTX 3060).
			if config.fps > 60 {
				let _ = codec.SetValue(&CODECAPI_AVEncCommonQualityVsSpeed, &VARIANT::from(0_u32));
			}
			let _ = codec.SetValue(
				&CODECAPI_AVEncCommonRateControlMode,
				&VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32),
			);
			let _ = codec.SetValue(
				&CODECAPI_AVEncCommonMeanBitRate,
				&VARIANT::from(config.bit_rate),
			);
			let _ = codec.SetValue(
				&CODECAPI_AVEncMPVDefaultBPictureCount,
				&VARIANT::from(0_u32),
			);
			let _ = codec.SetValue(
				&CODECAPI_AVEncMPVGOPSize,
				&VARIANT::from(config.keyframe_interval),
			);

			let output = video_type(config, MFVideoFormat_H264)?;
			output
				.SetUINT32(&MF_MT_AVG_BITRATE, config.bit_rate)
				.map_err(|_| UNAVAILABLE)?;
			// Advisory: an encoder that rejects the attribute keeps its own default profile.
			let _ = output.SetUINT32(
				&MF_MT_MPEG2_PROFILE,
				match config.profile {
					Profile::Baseline => eAVEncH264VProfile_Base.0 as u32,
					Profile::Main => eAVEncH264VProfile_Main.0 as u32,
				},
			);
			transform
				.SetOutputType(0, &output, 0)
				.map_err(|_| UNAVAILABLE)?;

			let input = video_type(config, MFVideoFormat_NV12)?;
			input
				.SetUINT32(&MF_MT_DEFAULT_STRIDE, config.width)
				.map_err(|_| UNAVAILABLE)?;
			transform
				.SetInputType(0, &input, 0)
				.map_err(|_| UNAVAILABLE)?;

			let info = transform.GetOutputStreamInfo(0).map_err(|_| UNAVAILABLE)?;
			// cbSize is minimum output-buffer capacity, not the encoded sample length.
			// Permit a bounded raw-picture-sized allocation while keeping the transport's
			// compressed frame cap enforced by sample_bytes after ProcessOutput.
			let max_buffer_bytes = (config.width as usize)
				.checked_mul(config.height as usize)
				.and_then(|pixels| pixels.checked_mul(4))
				.filter(|bytes| *bytes <= crate::screen::MAX_RAW_BYTES)
				.ok_or(UNAVAILABLE)?
				.max(config.max_bytes);
			let provides_samples = info.dwFlags
				& (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
					| MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32)
				!= 0;
			if !provides_samples {
				output_buffer_size(&info, max_buffer_bytes)?;
			}
			let events = transform.cast().map_err(|_| UNAVAILABLE)?;
			let (send, received) = mpsc::sync_channel(1);
			let name = friendly_name(&activate.0);
			transform
				.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
				.map_err(|_| UNAVAILABLE)?;
			transform
				.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
				.map_err(|_| UNAVAILABLE)?;
			Ok(Self {
				name,
				transform,
				events,
				sink: EventSink(send).into(),
				received,
				waiting: false,
				codec,
				_activate: activate,
				_manager: manager,
				_runtime: runtime,
				frame: 0,
				duration: 10_000_000 / i64::from(config.fps),
				max_bytes: config.max_bytes,
				max_buffer_bytes,
				need_input: 0,
				have_output: 0,
				provides_samples,
			})
		}
	}

	pub(crate) fn name(&self) -> &str {
		&self.name
	}

	pub(crate) fn set_bitrate(&mut self, bitrate: u32) -> Result<(), &'static str> {
		// SAFETY: Dynamic codec control stays on the encoder's owning worker.
		unsafe {
			self.codec
				.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(bitrate))
				.map_err(|_| FAILED)
		}
	}

	pub(crate) fn encode(
		&mut self,
		y: &[u8],
		u: &[u8],
		v: &[u8],
		force_keyframe: bool,
	) -> Result<(Vec<u8>, bool), &'static str> {
		let length = y
			.len()
			.checked_add(u.len())
			.and_then(|length| length.checked_add(v.len()))
			.filter(|_| u.len() == v.len() && y.len() == u.len() * 4)
			.ok_or(FAILED)?;
		self.encode_with(length, force_keyframe, |picture| {
			i420_to_nv12(y, u, v, picture)
		})
	}

	/// Encode one `length`-byte NV12 picture that `fill` writes into the native buffer.
	pub(crate) fn encode_with(
		&mut self,
		length: usize,
		force_keyframe: bool,
		fill: impl FnOnce(&mut [u8]) -> Result<(), &'static str>,
	) -> Result<(Vec<u8>, bool), &'static str> {
		// SAFETY: The allocation is exactly the validated NV12 size; Lock is balanced by Unlock.
		let buffer = unsafe {
			let native_length = u32::try_from(length).map_err(|_| FAILED)?;
			let buffer = MFCreateMemoryBuffer(native_length).map_err(|_| FAILED)?;
			let mut data = std::ptr::null_mut();
			let mut capacity = 0;
			buffer
				.Lock(&mut data, Some(&mut capacity), None)
				.map_err(|_| FAILED)?;
			if data.is_null() || capacity < native_length {
				let _ = buffer.Unlock();
				return Err(FAILED);
			}
			let destination = std::slice::from_raw_parts_mut(data, length);
			if fill(destination).is_err() {
				let _ = buffer.Unlock();
				return Err(FAILED);
			}
			buffer.Unlock().map_err(|_| FAILED)?;
			buffer.SetCurrentLength(native_length).map_err(|_| FAILED)?;
			buffer
		};
		self.submit(&buffer, force_keyframe)
	}

	/// Encode one capture-device NV12 texture in place.
	pub(crate) fn encode_surface(
		&mut self,
		surface: &Surface,
		force_keyframe: bool,
	) -> Result<(Vec<u8>, bool), &'static str> {
		// SAFETY: The buffer holds its own reference to the texture until the sample is released.
		let buffer = unsafe {
			let buffer =
				MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &surface.texture, 0, false)
					.map_err(|_| FAILED)?;
			let length = buffer
				.cast::<IMF2DBuffer>()
				.and_then(|buffer| buffer.GetContiguousLength())
				.map_err(|_| FAILED)?;
			buffer.SetCurrentLength(length).map_err(|_| FAILED)?;
			buffer
		};
		self.submit(&buffer, force_keyframe)
	}

	fn submit(
		&mut self,
		buffer: &IMFMediaBuffer,
		force_keyframe: bool,
	) -> Result<(Vec<u8>, bool), &'static str> {
		self.wait_for_input()?;
		if force_keyframe {
			// SAFETY: Codec control is called on the owning worker before this input sample.
			unsafe {
				self.codec
					// Microsoft specifies ULONG (VT_UI4), not VARIANT_BOOL. A rejected
					// command otherwise silently sends camera and screen share to software.
					.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &force_keyframe_value())
					.map_err(|_| FAILED)?;
			}
		}
		// SAFETY: The sample and buffer are owned COM objects passed to the transform's worker.
		unsafe {
			let sample = MFCreateSample().map_err(|_| FAILED)?;
			sample.AddBuffer(buffer).map_err(|_| FAILED)?;
			sample
				.SetSampleTime(self.frame * self.duration)
				.map_err(|_| FAILED)?;
			sample
				.SetSampleDuration(self.duration)
				.map_err(|_| FAILED)?;
			self.frame += 1;
			self.transform
				.ProcessInput(0, &sample, 0)
				.map_err(|_| FAILED)?;
		}
		self.wait_for_output()?;
		self.take_output()
	}

	fn wait_for_input(&mut self) -> Result<(), &'static str> {
		self.wait_until(|encoder| encoder.need_input != 0)?;
		self.need_input -= 1;
		Ok(())
	}

	fn wait_for_output(&mut self) -> Result<(), &'static str> {
		self.wait_until(|encoder| encoder.have_output != 0)?;
		self.have_output -= 1;
		Ok(())
	}

	fn wait_until(&mut self, ready: impl Fn(&Self) -> bool) -> Result<(), &'static str> {
		// A game can hold the GPU for a few hundred milliseconds (loading a level); only an
		// encoder silent for a whole second is treated as failed and reopened.
		let deadline = Instant::now() + Duration::from_secs(1);
		while !ready(self) {
			if !self.waiting {
				// SAFETY: One request at a time, from the worker that owns this MFT.
				unsafe {
					self.events.BeginGetEvent(
						&self.sink,
						&self.events.cast::<IUnknown>().map_err(|_| FAILED)?,
					)
				}
				.map_err(|_| FAILED)?;
				self.waiting = true;
			}
			let kind = self
				.received
				.recv_timeout(deadline.saturating_duration_since(Instant::now()))
				.map_err(|_| FAILED)?;
			self.waiting = false;
			match kind.map_err(|_| FAILED)? as i32 {
				kind if kind == METransformNeedInput.0 => self.need_input += 1,
				kind if kind == METransformHaveOutput.0 => self.have_output += 1,
				kind if kind == MEError.0 => return Err(FAILED),
				_ => {}
			}
		}
		Ok(())
	}

	fn take_output(&self) -> Result<(Vec<u8>, bool), &'static str> {
		// SAFETY: The output struct is fully initialized. We take ownership of either the
		// transform-provided sample or our cloned sample before releasing its native fields.
		unsafe {
			let own = if self.provides_samples {
				None
			} else {
				let info = self.transform.GetOutputStreamInfo(0).map_err(|_| FAILED)?;
				let size = output_buffer_size(&info, self.max_buffer_bytes)?;
				let buffer = MFCreateMemoryBuffer(size).map_err(|_| FAILED)?;
				let sample = MFCreateSample().map_err(|_| FAILED)?;
				sample.AddBuffer(&buffer).map_err(|_| FAILED)?;
				Some(sample)
			};
			let mut output = MFT_OUTPUT_DATA_BUFFER {
				dwStreamID: 0,
				pSample: std::mem::ManuallyDrop::new(own.clone()),
				dwStatus: 0,
				pEvents: std::mem::ManuallyDrop::new(None),
			};
			let mut status = 0;
			let result =
				self.transform
					.ProcessOutput(0, std::slice::from_mut(&mut output), &mut status);
			let sample = std::mem::ManuallyDrop::into_inner(output.pSample).or(own);
			drop(std::mem::ManuallyDrop::into_inner(output.pEvents));
			result.map_err(|_| FAILED)?;
			let sample = sample.ok_or(FAILED)?;
			let data = sample_bytes(&sample, self.max_bytes)?;
			crate::video::validate_source(&data).map_err(|_| FAILED)?;
			let keyframe = crate::video_receive::is_keyframe(&data);
			Ok((data, keyframe))
		}
	}
}

/// The activation's friendly name, or a generic one when it has none.
fn friendly_name(activate: &IMFActivate) -> String {
	let mut text = windows::core::PWSTR::null();
	let mut length = 0;
	// SAFETY: Media Foundation allocates the string; it is copied, then freed once.
	unsafe {
		if activate
			.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut text, &mut length)
			.is_err()
		{
			return "Hardware H.264 encoder".into();
		}
		let name = text.to_string().unwrap_or_default();
		CoTaskMemFree(Some(text.0.cast()));
		name.chars().take(80).collect()
	}
}

fn force_keyframe_value() -> VARIANT {
	VARIANT::from(1_u32)
}

fn output_buffer_size(info: &MFT_OUTPUT_STREAM_INFO, limit: usize) -> Result<u32, &'static str> {
	if info.cbSize == 0 || info.cbSize as usize > limit {
		return Err(FAILED);
	}
	Ok(info.cbSize)
}

impl Drop for Encoder {
	fn drop(&mut self) {
		// SAFETY: Stop immediately; unsent video is disposable and flushing avoids blocking teardown.
		unsafe {
			let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
			let _ = self
				.transform
				.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
			// Ends a still pending event request, which holds the transform until answered.
			let _ = self
				.transform
				.cast::<IMFShutdown>()
				.and_then(|transform| transform.Shutdown());
		}
	}
}

/// Every hardware H.264 encoder in Windows' preference order.
/// Limited to one GPU when `adapter` is given.
unsafe fn hardware_encoders(adapter: Option<LUID>) -> Result<Vec<IMFActivate>, &'static str> {
	unsafe {
		let input = MFT_REGISTER_TYPE_INFO {
			guidMajorType: MFMediaType_Video,
			guidSubtype: MFVideoFormat_NV12,
		};
		let output = MFT_REGISTER_TYPE_INFO {
			guidMajorType: MFMediaType_Video,
			guidSubtype: MFVideoFormat_H264,
		};
		let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER;
		let mut entries = std::ptr::null_mut();
		let mut count = 0;
		match adapter {
			Some(adapter) => {
				let mut attributes = None;
				MFCreateAttributes(&mut attributes, 1).map_err(|_| UNAVAILABLE)?;
				let attributes = attributes.ok_or(UNAVAILABLE)?;
				let luid = std::slice::from_raw_parts(
					(&raw const adapter).cast::<u8>(),
					size_of::<LUID>(),
				);
				attributes
					.SetBlob(&MFT_ENUM_ADAPTER_LUID, luid)
					.map_err(|_| UNAVAILABLE)?;
				MFTEnum2(
					MFT_CATEGORY_VIDEO_ENCODER,
					flags,
					Some(&input),
					Some(&output),
					&attributes,
					&mut entries,
					&mut count,
				)
			}
			None => MFTEnumEx(
				MFT_CATEGORY_VIDEO_ENCODER,
				flags,
				Some(&input),
				Some(&output),
				&mut entries,
				&mut count,
			),
		}
		.map_err(|_| UNAVAILABLE)?;
		if entries.is_null() {
			return Err(UNAVAILABLE);
		}
		if count == 0 {
			CoTaskMemFree(Some(entries.cast()));
			return Err(UNAVAILABLE);
		}
		let entries_slice = std::slice::from_raw_parts_mut(entries, count as usize);
		let encoders = entries_slice.iter_mut().filter_map(Option::take).collect();
		CoTaskMemFree(Some(entries.cast()));
		Ok(encoders)
	}
}

unsafe fn video_type(
	config: Config,
	subtype: windows::core::GUID,
) -> Result<IMFMediaType, &'static str> {
	unsafe {
		let media_type = MFCreateMediaType().map_err(|_| UNAVAILABLE)?;
		media_type
			.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
			.map_err(|_| UNAVAILABLE)?;
		media_type
			.SetGUID(&MF_MT_SUBTYPE, &subtype)
			.map_err(|_| UNAVAILABLE)?;
		media_type
			.SetUINT64(
				&MF_MT_FRAME_SIZE,
				(u64::from(config.width) << 32) | u64::from(config.height),
			)
			.map_err(|_| UNAVAILABLE)?;
		media_type
			.SetUINT64(&MF_MT_FRAME_RATE, u64::from(config.fps) << 32 | 1)
			.map_err(|_| UNAVAILABLE)?;
		media_type
			.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, 1_u64 << 32 | 1)
			.map_err(|_| UNAVAILABLE)?;
		media_type
			.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
			.map_err(|_| UNAVAILABLE)?;
		Ok(media_type)
	}
}

fn sample_bytes(sample: &IMFSample, max_bytes: usize) -> Result<Vec<u8>, &'static str> {
	// SAFETY: Length is bounded before allocation; Lock's pointer is borrowed until Unlock.
	unsafe {
		if sample.GetTotalLength().map_err(|_| FAILED)? as usize > max_bytes {
			return Err(FAILED);
		}
		let buffer = sample.ConvertToContiguousBuffer().map_err(|_| FAILED)?;
		let mut data = std::ptr::null_mut();
		let mut capacity = 0;
		let mut length = 0;
		buffer
			.Lock(&mut data, Some(&mut capacity), Some(&mut length))
			.map_err(|_| FAILED)?;
		let result = if data.is_null() || length > capacity || length as usize > max_bytes {
			Err(FAILED)
		} else {
			Ok(std::slice::from_raw_parts(data, length as usize).to_vec())
		};
		buffer.Unlock().map_err(|_| FAILED)?;
		result
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn larger_native_buffer_does_not_relax_encoded_sample_limit() {
		let _runtime = Runtime::open().unwrap();
		let limit = crate::camera::MAX_ENCODED_BYTES;
		// Synthetic memory only: no transform, GPU, capture device or transport.
		unsafe {
			let capacity = 640 * 480 * 3 / 2;
			assert!(capacity > limit);
			let buffer = MFCreateMemoryBuffer(capacity as u32).unwrap();
			let mut data = std::ptr::null_mut();
			buffer.Lock(&mut data, None, None).unwrap();
			std::ptr::write_bytes(data, 0x2a, capacity);
			buffer.Unlock().unwrap();
			buffer.SetCurrentLength(limit as u32).unwrap();
			let sample = MFCreateSample().unwrap();
			sample.AddBuffer(&buffer).unwrap();
			let encoded = sample_bytes(&sample, limit).unwrap();
			assert_eq!(encoded.len(), limit);
			assert!(encoded.iter().all(|&byte| byte == 0x2a));
			buffer.SetCurrentLength(limit as u32 + 1).unwrap();
			assert!(sample_bytes(&sample, limit).is_err());
		}

		{
			let mut info = MFT_OUTPUT_STREAM_INFO {
				dwFlags: 0,
				cbSize: 1280 * 720 * 3 / 2,
				cbAlignment: 0,
			};
			assert!(info.cbSize as usize > crate::camera::MAX_ENCODED_BYTES);
			assert_eq!(
				output_buffer_size(&info, 1280 * 720 * 4).unwrap(),
				info.cbSize
			);
			assert!(output_buffer_size(&info, 1024).is_err());
			info.cbSize = 0;
			assert!(output_buffer_size(&info, 1280 * 720 * 4).is_err());
			info.cbSize = u32::MAX;
			assert!(output_buffer_size(&info, 1280 * 720 * 4).is_err());
		}

		{
			let value = force_keyframe_value();
			assert_eq!(value.vt(), windows::Win32::System::Variant::VT_UI4);
			assert_eq!(u32::try_from(&value).unwrap(), 1);
		}
	}

	/// A busy game-like picture plane: random flat blocks, `block` pixels square.
	fn blocks(seed: &mut u32, width: usize, height: usize, block: usize) -> Vec<u8> {
		let columns = width.div_ceil(block);
		let shades: Vec<u8> = (0..columns * height.div_ceil(block))
			.map(|_| {
				*seed ^= *seed << 13;
				*seed ^= *seed >> 17;
				*seed ^= *seed << 5;
				*seed as u8
			})
			.collect();
		(0..width * height)
			.map(|index| shades[index / width / block * columns + index % width / block])
			.collect()
	}

	/// A keyframe or scene change far above the frame budget queues behind the uplink and
	/// delays every later picture. NVENC's low-latency CBR keeps them near 1.4x on its own
	/// (it ignores CODECAPI_AVEncCommonBufferSize), so a regression shows up here.
	#[test]
	#[ignore = "needs a hardware H.264 encoder"]
	fn hard_pictures_stay_near_the_frame_budget() {
		let (width, height, fps, bit_rate) = (1280, 720, 60, 4_000_000);
		let mut encoder = Encoder::new(Config {
			width,
			height,
			fps,
			bit_rate,
			max_bytes: 4 << 20,
			keyframe_interval: 3000,
			profile: Profile::Main,
		})
		.unwrap();
		let budget = (bit_rate / 8 / fps) as usize;
		let mut seed = 0x2545_f491;
		let mut planes = (Vec::new(), Vec::new(), Vec::new());
		let mut sizes = Vec::new();
		for index in 0..90 {
			// A new random picture every 30 frames: the IDR and two hard scene changes.
			if index % 30 == 0 {
				let (width, height) = (width as usize, height as usize);
				planes = (
					blocks(&mut seed, width, height, 32),
					blocks(&mut seed, width / 2, height / 2, 16),
					blocks(&mut seed, width / 2, height / 2, 16),
				);
			}
			let (data, _) = encoder
				.encode(&planes.0, &planes.1, &planes.2, false)
				.unwrap();
			if !data.is_empty() {
				sizes.push(data.len());
			}
		}
		let largest = sizes.iter().copied().max().unwrap();
		eprintln!(
			"{}: budget {budget} B, largest {largest} B ({:.1}x), total {} B over {} pictures",
			encoder.name(),
			largest as f64 / budget as f64,
			sizes.iter().sum::<usize>(),
			sizes.len()
		);
		assert!(largest <= budget * 4, "largest picture {largest} B");
	}
}
