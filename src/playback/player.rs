use std::{path::PathBuf, time::Duration};

use clap::Parser;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use indicatif::ProgressBar;
use itertools::Itertools;
use minifb::{Key, Window, WindowOptions};
use num::traits::ConstZero;
use palette::{Srgb, rgb::channels::Argb};
use triple_buffer::TripleBuffer;
#[cfg(not(windows))] use display_info::DisplayInfo;

use crate::{
	audio::{VoiceStateFlt, packet::Sample}, encoder::media_container::{MediaFile, Packet, PacketContent}, math::*, video::{braille, cmd::packet::Frame},
};
use super::{self as shared, DrawOptions, DrawTarget, Gpu, VoiceState};

#[derive(Parser, Debug)]
pub struct Cli {
	#[arg(short = 'i', long = "in", help = "Path to image or video to encode")]
	pub in_path: PathBuf,

	#[arg(short = 'd', long = "diff", help = "visualize difference from last frame")]
	pub diff: bool,

	#[arg(short = 'r', long = "raw", help = "visualize underlying braille symbols")]
	pub show_raw: bool,

	#[arg(short = 'e', long = "export", help = "write frames to file")]
	pub export: bool,

	#[arg(
		long = "matrix-gap-size",
		help = "sub-pixels to skip between matrix cells, defaults to 0 to omitted",
		conflicts_with = "matrix_screen_size",
	)]
	pub matrix_gap_size: Option<Size<usize>>,

	#[arg(
		long = "matrix-screen-size",
		help = "screen size of matrix segments, this is used to derive the matrix gap size",
		conflicts_with = "matrix_gap_size",
	)]
	pub matrix_screen_size: Option<Size<usize>>,

	#[arg(
		short = 's',
		long = "scale",
		help = "integer scale of screens, defaults to the largest one that fits the primary display (the whole matrix when playing one)",
		value_parser = clap::value_parser!(u32).range(1..),
	)]
	pub scale: Option<u32>,

	#[arg(
		short = 'S',
		long = "vst",
		help = "how many seconds of smoothing to apply to each voice to reduce popping",
		default_value_t = humantime::Duration::from(Duration::from_millis(1)),
	)]
	pub voice_smooth_time: humantime::Duration,
}

#[cfg(windows)]
fn remove_title_bar(window: &Window) {
	use windows::Win32::Foundation::HWND;
	use windows::Win32::UI::WindowsAndMessaging::{
		GetWindowLongW, SetWindowLongW, SetWindowPos,
		GWL_STYLE, SWP_FRAMECHANGED, SWP_NOMOVE, SWP_NOZORDER,
		WS_CAPTION, WS_THICKFRAME, WS_MINIMIZEBOX, WS_MAXIMIZEBOX, WS_SYSMENU, HWND_TOP,
	};

	unsafe {
		let hwnd = HWND(window.get_window_handle());

		let style = GetWindowLongW(hwnd, GWL_STYLE);
		let remove = (WS_CAPTION | WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX | WS_SYSMENU).0 as i32;
		SetWindowLongW(hwnd, GWL_STYLE, style & !remove);

		let size = window.get_size();
		SetWindowPos(
			hwnd,
			Some(HWND_TOP),
			0, 0,
			size.0 as i32,
			size.1 as i32,
			SWP_NOMOVE | SWP_NOZORDER | SWP_FRAMECHANGED,
		).unwrap();
	}
}

/// the part of the primary display windows may cover, which leaves out the taskbar
#[cfg(windows)]
fn screen_area() -> Option<(Point<isize>, Size<usize>)> {
	use windows::Win32::Foundation::RECT;
	use windows::Win32::UI::WindowsAndMessaging::{SystemParametersInfoW, SPI_GETWORKAREA, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS};

	let mut rect = RECT::default();
	unsafe {
		SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(&mut rect as *mut RECT as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0)).ok()?;
	}
	Some((
		Point::new(rect.left as isize, rect.top as isize),
		Size::new((rect.right - rect.left) as usize, (rect.bottom - rect.top) as usize),
	))
}

#[cfg(not(windows))]
fn screen_area() -> Option<(Point<isize>, Size<usize>)> {
	let display = DisplayInfo::all().ok()?.into_iter().find(|d| d.is_primary)?;
	Some((
		Point::new(display.x as isize, display.y as isize),
		Size::new(display.width as usize, display.height as usize),
	))
}

/// how much the title bar and borders add to a window that keeps them
#[cfg(windows)]
fn decoration_size() -> Size<usize> {
	use windows::Win32::Foundation::RECT;
	use windows::Win32::UI::WindowsAndMessaging::{AdjustWindowRect, WS_OVERLAPPEDWINDOW, WS_MAXIMIZEBOX, WS_THICKFRAME};

	//the style minifb gives windows that can't be resized
	let style = WS_OVERLAPPEDWINDOW & !(WS_MAXIMIZEBOX | WS_THICKFRAME);
	let mut rect = RECT::default();
	match unsafe { AdjustWindowRect(&mut rect, style, false) } {
		Ok(()) => Size::new((rect.right - rect.left) as usize, (rect.bottom - rect.top) as usize),
		Err(_) => Size::ZERO,
	}
}

#[cfg(not(windows))]
fn decoration_size() -> Size<usize> {
	Size::ZERO
}

pub fn play(args: Cli) -> anyhow::Result<()> {
	let file = std::fs::read(&args.in_path)?;
	let file = MediaFile::from_bytes(&file)?;

	if file.header.num_tracks == 0 {
		eprintln!("No tracks");
		return Ok(());
	}

	let layouts: Vec<TrackLayout> = file.track_descs
		.iter()
		.enumerate()
		.filter(|(_, desc)| desc.content.is_video())
		.map(|(index, desc)| {
			let size_cells = desc.content.as_video().unwrap().size.cast::<usize>();
			let size_pixels = size_cells * braille::SIZE;

			let pos: Option<Point<isize>> = try {
				let (x, y) = desc.name.split_once(',')?;
				Point::new(
					x.trim().parse().ok()?,
					y.trim().parse().ok()?,
				)
			};

			//where the track sits in the matrix, in unscaled pixels
			let matrix_pos = pos.map(|pos| {
				let gap_size = args.matrix_gap_size
					.or_else(|| args.matrix_screen_size
						.map(|matrix_screen_size| {
							let gap = crate::encoder::cli::compute_gap_size(size_pixels, matrix_screen_size);
							eprintln!("auto-gap: {}", gap);
							gap
						}))
					.unwrap_or(Size::ZERO);

				pos * (size_pixels + gap_size).cast::<isize>()
			});

			TrackLayout { index, name: &desc.name, size_cells, size_pixels, matrix_pos }
		})
		.collect();

	let screen = screen_area();
	let display_pos = screen.map_or(Point::ZERO, |(pos, _)| pos);
	let display_size = screen.map(|(_, size)| size);
	let decoration = decoration_size();

	//the whole matrix shares one scale, so its bounds have to fit the display together
	let matrix_bounds = layouts
		.iter()
		.filter_map(|layout| layout.matrix_pos.map(|pos| (pos, layout.size_pixels.cast::<isize>())))
		.fold(None, |bounds: Option<(Point<isize>, Point<isize>)>, (pos, size)| {
			let end = Point::new(pos.x + size.w, pos.y + size.h);
			Some(match bounds {
				None => (pos, end),
				Some((min, max)) => (
					Point::new(min.x.min(pos.x), min.y.min(pos.y)),
					Point::new(max.x.max(end.x), max.y.max(end.y)),
				),
			})
		});
	let matrix_scale = matrix_bounds.map(|(min, max)| {
		let size = Size::new(max.x - min.x, max.y - min.y).cast::<usize>();
		pick_scale(args.scale, size, display_size)
	});
	//centers the matrix on the display
	let matrix_origin = matrix_bounds.zip(matrix_scale).map(|((min, max), scale)| {
		let scale = scale as isize;
		let size = Point::new(max.x - min.x, max.y - min.y) * scale;
		let free = display_size.map_or(Point::ZERO, |d| Point::new(d.w as isize, d.h as isize) - size);
		display_pos + Point::new(free.x.max(0), free.y.max(0)) / 2 - min * scale
	});

	let video_tracks = layouts
		.into_iter()
		.map(|layout| {
			let scale = match layout.matrix_pos {
				Some(_) => matrix_scale.unwrap(),
				//the title bar and borders have to fit too
				None => pick_scale(args.scale, layout.size_pixels, display_size.map(|d| Size::new(
					d.w.saturating_sub(decoration.w),
					d.h.saturating_sub(decoration.h),
				))),
			};
			let window_size = layout.size_pixels * scale;

			let mut window = Window::new(
				&format!("Playing: {}", layout.name),
				window_size.w,
				window_size.h,
				WindowOptions {
					resize: false,
					..Default::default()
				},
			).expect("Failed to open window");

			if let Some(pos) = layout.matrix_pos {
				#[cfg(windows)] remove_title_bar(&window);

				let pos = matrix_origin.unwrap() + pos * scale as isize;
				window.set_position(pos.x, pos.y);
			} else if let Some(display_size) = display_size {
				//minifb positions the outer window, so center that
				let free = display_size.cast::<isize>() - (window_size + decoration).cast::<isize>();
				let pos = display_pos + Point::new(free.x.max(0), free.y.max(0)) / 2;
				window.set_position(pos.x, pos.y);
			}

			VideoTrack {
				id: layout.index as u8,
				window,
				target: DrawTarget::new(layout.size_pixels, layout.size_cells, 0xff00ff),
				gpu: Gpu::new(),
				scale,
				scaled: Vec::new(),
			}
		})
		.collect();

	let audio_track = file.track_descs
		.iter()
		.enumerate()
		.filter(|(_, desc)| desc.content.is_audio())
		.next()
		.map(|(id, _)| AudioTrack {
			id: id as u8,
			next_frame_index: 0,
		});

	//a tape drive plays the pcm on its own, so the preview just runs through it next to the packets
	let mut pcm = file.track_descs
		.iter()
		.enumerate()
		.find(|(_, desc)| desc.content.is_pcm())
		.map(|(id, desc)| PcmTrack {
			samples: shared::decode_pcm(&file, id as u8),
			sample_rate: desc.content.as_pcm().unwrap().sample_rate as f32,
			pos: 0.0,
		});

	let voices = TripleBuffer::new(&vec![VoiceStateFlt::default(); audio_track.as_ref().map_or(0, |audio_track| file.track_descs[audio_track.id as usize].content.as_audio().unwrap().num_voices as usize)]);
	let (voices_in, mut voices_out) = voices.split();

	let packets = file.packets();
	let progress = ProgressBar::new(packets.len() as u64)
		.with_style(shared::progress_style());

	let mut render_state = RenderState {
		file: &file,
		packets,
		timer: std::time::Instant::now(),
		next_packet_index: 0,
		is_done: false,
		progress,

		video_tracks,
		audio_track,
		sound_card: SoundCard {
			voices: voices_in,
		},
	};

	// ── Audio ─────────────────────────────────────────────────
	let host = cpal::default_host();
	let device = host.default_output_device().expect("No audio output device");
	let config = device.default_output_config().expect("No default output config");

	let sample_rate = config.sample_rate() as f32;
	let channels = config.channels() as usize;

	let mut voice_states: Vec<VoiceState> = voices_out
		.output_buffer()
		.iter()
		.map(|v| VoiceState::new(v.frequency))
		.collect();

	let coefficient = shared::smooth_coefficient(sample_rate, args.voice_smooth_time.into());

	let stream = device.build_output_stream(
		config.into(),
		move |data: &mut [f32], _| {
			for frame in data.chunks_exact_mut(channels) {
				let voices = voices_out.read();
				let mut sample = 0.0;

				for (voice, state) in voices.iter().zip_eq(voice_states.iter_mut()) {
					sample += state.advance(voice, sample_rate, coefficient);
				}
				if let Some(pcm) = &mut pcm {
					sample += pcm.advance(sample_rate);
				}

				frame.fill(sample);
			}
		},
		|err| eprintln!("Audio error: {err}"),
		None,
	).expect("Failed to build audio stream");

	stream.play().expect("Failed to start audio stream");

	'outer: loop {
		render(&mut render_state, &args)?;
		//without windows there is nothing to close, so stop once everything played
		if render_state.video_tracks.is_empty() && render_state.is_done && render_state.timer.elapsed() >= file_length(&file) {
			break;
		}

		for video_track in render_state.video_tracks.iter_mut() {
			if !video_track.window.is_open() || video_track.window.is_key_down(Key::Escape) { break 'outer; }

			video_track.present();
		}
	}
	Ok(())
}

fn file_length(file: &MediaFile) -> Duration {
	file.track_descs
		.iter()
		.enumerate()
		.map(|(track_id, desc)| match desc.content.as_pcm() {
			Some(pcm) => shared::pcm_duration(pcm, file.get_pcm(track_id as u8)),
			None => (Frac::from(desc.num_packets) * desc.rate.cast::<u32>()).into(),
		})
		.max()
		.unwrap_or(Duration::ZERO)
}

struct PcmTrack {
	samples: Vec<f32>,
	sample_rate: f32,
	pos: f64,
}

impl PcmTrack {
	fn advance(&mut self, out_sample_rate: f32) -> f32 {
		let sample = self.samples.get(self.pos as usize).copied().unwrap_or(0.0);
		self.pos += (self.sample_rate / out_sample_rate) as f64;
		sample
	}
}

struct RenderState<'a> {
	file: &'a MediaFile,
	/// the packets of all streams, in play order
	packets: Vec<&'a Packet>,
	timer: std::time::Instant,
	next_packet_index: usize,
	is_done: bool,
	progress: ProgressBar,

	video_tracks: Vec<VideoTrack>,
	audio_track: Option<AudioTrack>,
	sound_card: SoundCard,
}

struct SoundCard {
	voices: triple_buffer::Input<Vec<VoiceStateFlt>>,
}

fn render(state: &mut RenderState, args: &Cli) -> anyhow::Result<()> {
	if state.is_done { return Ok(()); }

	let elapsed = state.timer.elapsed();
	let present_time = Frac::from(elapsed.as_secs()) + Frac::new(elapsed.subsec_nanos(), shared::NANOS_PER_SEC).cast();

	let length = &file_length(state.file);

	#[cfg(not(feature = "log"))]
	state.progress.set_message(format!("{}/{}",
		humantime::Duration::from(shared::clean_duration(elapsed)),
		humantime::Duration::from(shared::clean_duration(*length)),
	));

	#[cfg(feature = "log")] {
		eprintln!("t:{}/{}, p:{}/{}",
			humantime::Duration::from(shared::clean_duration(elapsed)),
			humantime::Duration::from(shared::clean_duration(*length)),
			state.next_packet_index,
			state.packets.len(),
		);
	}

	let opts = DrawOptions { diff: args.diff, show_raw: args.show_raw };

	for packet in state.packets
		.iter()
		.skip(state.next_packet_index)
	{
		match &packet.content {
			PacketContent::Video(frame) => {
				let track = state.video_tracks
					.iter_mut()
					.filter(|t| t.id == packet.track_id)
					.next()
					.unwrap();
				let desc = &state.file.track_descs[track.id as usize];

				if Frac::from(track.target.frame_index) * desc.rate.cast::<u64>() > present_time { break; } //SAFETY: packets are ordered, so break on the first one like this is ok
				state.progress.inc(1);

				if args.diff && frame.commands_len > 0 {
					for pixel in track.target.image.buffer_mut() {
						*pixel = 0xff0000;
					}
				}
				track.draw_packet(&opts, frame)?;

				if args.export {
					let path = format!("{}_{}_{}.png",
						shared::stem(&args.in_path).unwrap(),
						desc.name,
						track.target.frame_index - 1,
					);
					eprintln!("{}", path);
					shared::write_image(path, track.target.image
						.iter()
						.map(|p| Srgb::<u8>::from_u32::<Argb>(*p)))?;
				}
			},
			PacketContent::Audio(sample) if Some(packet.track_id) == state.audio_track.as_ref().map(|audio_track| audio_track.id) => {
				if let Some(track) = &mut state.audio_track {
					let desc = &state.file.track_descs[track.id as usize];

					if Frac::from(track.next_frame_index) * desc.rate.cast::<u64>() > present_time { break; } //SAFETY: packets are ordered, so break on the first one like this is ok
					track.next_frame_index += 1;
					state.progress.inc(1);

					track.play_packet(&mut state.sound_card, sample)?;
				}
			},
			_ => {},
		}
		state.next_packet_index += 1;
	}

	if state.next_packet_index >= state.packets.len() {
		state.is_done = true;
		for voice in state.sound_card.voices.input_buffer_publisher().iter_mut() {
			voice.frequency = 0.0;
			voice.volume = 0.0;
		}
	}
	Ok(())
}

struct TrackLayout<'a> {
	index: usize,
	name: &'a str,
	size_cells: Size<usize>,
	size_pixels: Size<usize>,
	/// position in the matrix in unscaled pixels, if the track is part of one
	matrix_pos: Option<Point<isize>>,
}

/// the forced scale, or the largest integer scale at which `content` still fits the display
fn pick_scale(forced: Option<u32>, content: Size<usize>, display: Option<Size<usize>>) -> usize {
	if let Some(scale) = forced { return scale as usize; }
	let Some(display) = display else { return 1; };
	(display.w / content.w.max(1))
		.min(display.h / content.h.max(1))
		.max(1)
}

struct VideoTrack {
	id: u8,
	window: Window,
	target: DrawTarget,
	gpu: Gpu,
	/// integer upscale applied before presenting, minifb only scales by powers of two
	scale: usize,
	scaled: Vec<u32>,
}

impl VideoTrack {
	fn present(&mut self) {
		let size = self.target.image.size();
		if self.scale == 1 {
			self.window
				.update_with_buffer(self.target.image.buffer(), size.w, size.h)
				.expect("Failed to update window");
			return;
		}

		let scaled_size = size * self.scale;
		self.scaled.resize(scaled_size.area(), 0);
		for (y, row) in self.target.image.buffer().chunks_exact(size.w).enumerate() {
			let first = y * self.scale * scaled_size.w;
			for (x, pixel) in row.iter().enumerate() {
				let start = first + x * self.scale;
				self.scaled[start..start + self.scale].fill(*pixel);
			}
			for i in 1..self.scale {
				self.scaled.copy_within(first..first + scaled_size.w, first + i * scaled_size.w);
			}
		}

		self.window
			.update_with_buffer(&self.scaled, scaled_size.w, scaled_size.h)
			.expect("Failed to update window");
	}

	fn draw_packet(&mut self, opts: &DrawOptions, packet: &Frame) -> anyhow::Result<()> {
		self.target.draw_packet(&mut self.gpu, opts, packet)
	}
}

struct AudioTrack {
	id: u8,
	next_frame_index: u64,
}

impl AudioTrack {
	pub fn play_packet(&mut self, state: &mut SoundCard, packet: &Sample) -> anyhow::Result<()> {
		for (voice, target) in state.voices
			.input_buffer_publisher()
			.iter_mut()
			.zip_eq(&packet.voices)
		{
			*voice = shared::voice_target_from_sample(target);
		}
		Ok(())
	}
}
