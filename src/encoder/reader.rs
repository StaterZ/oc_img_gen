use std::{
	ops::RangeInclusive,
	time::Duration,
};
use indicatif::{MultiProgress, ProgressBar};
use ffmpeg_next::{
	codec::Context as CodecCtx,
	util::error::Error as FfmpegError,
	decoder::decoder::Decoder as FfmpegDecoder,
	format::stream::Stream as FfmpegStream,
	format::context::Input as FfmpegInput,
	ffi::AV_NOPTS_VALUE,
};
use crate::math::*;
use super::muxer::PacketWriter;

pub struct ReaderData<'a, TDecoder: DecoderInterface> {
	stream_index: usize,
	pub decoder: TDecoder,
	time_base: Frac<i64>,
	pub receive_buffer: TDecoder::Frame,
	range_ts: RangeInclusive<i64>,
	pub is_done: bool,
	pub progress: ProgressBar,
	pub multi_progress: &'a MultiProgress,
}

pub trait DecoderInterface: Sized {
	type Frame: FrameInterface;

	fn new(decoder: FfmpegDecoder) -> Result<Self, FfmpegError>;

	fn receive_frame(&mut self, frame: &mut Self::Frame) -> Result<(), FfmpegError>;
	fn send_eof(&mut self) -> Result<(), FfmpegError>;
	fn send_packet<P: ffmpeg_next::packet::Ref>(&mut self, packet: &P) -> Result<(), FfmpegError>;
}

pub trait FrameInterface: Sized {
	fn empty() -> Self;

	fn pts(&self) -> Option<i64>;
}

impl<'a, TDecoder: DecoderInterface> ReaderData<'a, TDecoder> {
	pub fn new(
		name: &'static str,
		ictx: &FfmpegInput,
		stream: &FfmpegStream,
		multi_progress: &'a MultiProgress,
		range: &RangeInclusive<Option<Duration>>,
	) -> Self {
		let codec_ctx = CodecCtx::from_parameters(stream.parameters())
			.expect("failed to create codec context");

		let decoder = TDecoder::new(codec_ctx.decoder()).unwrap();

		let mut time_base = stream.time_base();
		if time_base.numerator() == 0 { time_base = stream.rate().invert(); }
		let time_base = Frac::from(time_base).cast::<i64>();
		let mut start_ts = stream.start_time();
		if start_ts == AV_NOPTS_VALUE { start_ts = 0; }
		let ns_to_ts = |ns: u128| (Frac::new(ns, std::time::Duration::SECOND.as_nanos()) / time_base.try_cast::<u128>().unwrap()).into_int_round() as i64;

		let mut duration_ts = stream.duration();
		if duration_ts == AV_NOPTS_VALUE || duration_ts <= 0 {
			//the container duration is in microseconds, not in stream ticks
			duration_ts = ns_to_ts(ictx.duration().max(0) as u128 * 1000);
		}

		let duration_ts = (duration_ts > 0).then_some(duration_ts);
		//with no known length, read until eof
		let end_ts = duration_ts.map_or(i64::MAX, |duration_ts| start_ts + duration_ts);

		//every stream counts time from the start of the container, so tracks whose streams start at different times stay in sync
		//and --start and --end are relative to it. the container start is in microseconds and can be negative
		let container_start_us = unsafe { (*ictx.as_ptr()).start_time }; //SAFETY: the context is open for as long as ictx lives
		let origin_ts = match container_start_us {
			AV_NOPTS_VALUE => start_ts,
			origin_us => {
				let origin_ts = ns_to_ts(origin_us.unsigned_abs() as u128 * 1000);
				if origin_us < 0 { -origin_ts } else { origin_ts }
			},
		};
		let range_ts = range.start().map_or(origin_ts, |start| origin_ts + ns_to_ts(start.as_nanos()))..=range.end().map_or(end_ts, |end| origin_ts + ns_to_ts(end.as_nanos()));

		//frames per stream tick. nb_frames is often not set (mkv, webm), so fall back to the frame rate
		let frames_per_ts = match duration_ts {
			Some(duration_ts) if stream.frames() > 0 => Some(Frac::new(stream.frames(), duration_ts)),
			_ => {
				let rate = stream.avg_frame_rate();
				let (sample_rate, frame_size) = unsafe {
					let params = stream.parameters().as_ptr();
					((*params).sample_rate, (*params).frame_size)
				};
				let frame_rate = if rate.numerator() > 0 && rate.denominator() > 0 {
					Some(Frac::from(rate).cast::<i64>())
				} else if sample_rate > 0 && frame_size > 0 {
					Some(Frac::new(sample_rate as i64, frame_size as i64))
				} else {
					None
				};
				frame_rate.map(|frame_rate| frame_rate * time_base)
			}
		};
		//a length of 0 means unknown, the bar still counts frames but has no eta
		let num_frames = match frames_per_ts {
			Some(frames_per_ts) if *range_ts.end() != i64::MAX => (frames_per_ts * (range_ts.end() - range_ts.start()).max(0)).into_int_round().max(0) as u64,
			_ => 0,
		};

		let progress = multi_progress.add(ProgressBar::new(num_frames)
			.with_style(crate::build_progress_style())
			.with_prefix(name));

		Self {
			stream_index: stream.index(),
			decoder,
			time_base,
			receive_buffer: TDecoder::Frame::empty(),
			range_ts,
			is_done: false,
			progress,
			multi_progress,
		}
	}

	pub fn init(&mut self) {
		if cfg!(not(feature = "log")) {
			self.progress.tick();
		}
	}

	//the frame count is only an estimate, so snap the bar to what was actually read
	pub fn finish(&self) {
		if cfg!(not(feature = "log")) {
			self.progress.set_length(self.progress.position());
			self.progress.finish();
		}
	}
}

pub trait Reader<'a> {
	type Decoder: DecoderInterface;

	fn get_data(&self) -> &ReaderData<'a, Self::Decoder>;
	fn get_data_mut(&mut self) -> &mut ReaderData<'a, Self::Decoder>;

	fn is_done(&self) -> bool {
		self.get_data().is_done
	}

	fn init(&mut self) {
		self.get_data_mut().init();
	}

	fn get_writers(&mut self) -> Vec<&mut dyn PacketWriter>;

	//one line per track for the summary printed after encoding
	fn report(&self) -> Vec<String> {
		Vec::new()
	}

	//tracks that are one block instead of packets hand it over after eof
	fn take_pcm(&mut self) -> Option<(u8, Vec<u8>)> {
		None
	}

	fn process(&mut self, stream_time_s: Frac<i64>, should_force_emit: bool);

	fn receive_and_process(&mut self, should_force_emit: bool) {
		let frame = &self.get_data().receive_buffer;

		let p = frame.pts().unwrap_or(0);
		if p < *self.get_data().range_ts.start() { return; } //await start
		if p > *self.get_data().range_ts.end() { //check if we're done yet
			self.get_data_mut().is_done = true;
			return;
		}
		let stream_time_s = Frac::from(p - self.get_data().range_ts.start()) * self.get_data().time_base;
		
		self.process(stream_time_s, should_force_emit);
		
		if cfg!(not(feature = "log")) {
			self.get_data().progress.inc(1);
		}
	}

	fn process_frame(&mut self, should_force_emit: bool) {
		while {
			let reader_data = self.get_data_mut(); //FUCK YOU RUST!!!!
			reader_data.decoder.receive_frame(&mut reader_data.receive_buffer).is_ok()
		} {
			self.receive_and_process(should_force_emit);
		}
	}

	fn try_process_packet(&mut self, stream: &ffmpeg_next::Stream, packet: &ffmpeg_next::Packet) -> bool {
		if stream.index() != self.get_data().stream_index { return false; }

		self.get_data_mut().decoder.send_packet(packet).unwrap();
		self.process_frame(false);
		true
	}

	fn on_eof(&mut self) { }

	fn process_eof(&mut self) {
		self.get_data_mut().decoder.send_eof().unwrap();
		self.process_frame(true);
		self.on_eof();
		self.get_data().finish();
	}
}

pub trait CommonReader {
	fn is_done(&self) -> bool;
	fn init(&mut self);
	fn get_writers(&mut self) -> Vec<&mut dyn PacketWriter>;
	fn report(&self) -> Vec<String>;
	fn take_pcm(&mut self) -> Option<(u8, Vec<u8>)>;
	fn try_process_packet(&mut self, stream: &ffmpeg_next::Stream, packet: &ffmpeg_next::Packet) -> bool;
	fn process_eof(&mut self);
}

impl<'a, T: Reader<'a>> CommonReader for T {
	fn is_done(&self) -> bool {
		Reader::is_done(self)
	}

	fn init(&mut self) {
		Reader::init(self)
	}

	fn get_writers(&mut self) -> Vec<&mut dyn PacketWriter> {
		Reader::get_writers(self)
	}

	fn report(&self) -> Vec<String> {
		Reader::report(self)
	}

	fn take_pcm(&mut self) -> Option<(u8, Vec<u8>)> {
		Reader::take_pcm(self)
	}

	fn try_process_packet(&mut self, stream: &ffmpeg_next::Stream, packet: &ffmpeg_next::Packet) -> bool {
		Reader::try_process_packet(self, stream, packet)
	}

	fn process_eof(&mut self) {
		Reader::process_eof(self)
	}
}
