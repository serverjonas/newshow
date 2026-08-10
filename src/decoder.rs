//! Decoder: FFmpeg-Anbindung (ffmpeg-next, in-process).
//!
//! Der Decoder läuft in einem eigenen Thread, dekodiert so schnell wie möglich
//! und schiebt Frames in eine begrenzte Queue. Die Master Clock entscheidet,
//! welche Frames tatsächlich angezeigt werden (Frame Dropping passiert später).

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use crossbeam_channel::Sender;
use ffmpeg_next::format::context::Input;
use ffmpeg_next::media::Type;
use ffmpeg_next::util::frame::video::Video;
use ffmpeg_next::Error as FfmpegError;
use std::time::{Duration, Instant};

use crate::stats::Stats;

pub struct VideoInfo {
    pub width: u32,
    pub height: u32,
    /// SAR (Sample Aspect Ratio) des Videostreams.
    pub sar_num: u32,
    pub sar_dem: u32,
    pub fps: f64,
    pub duration: Option<f64>,
}

impl VideoInfo {
    /// Effektives (Display-)Seitenverhältnis H/W inkl. SAR.
    pub fn aspect(&self) -> f64 {
        let sar = if self.sar_dem > 0 {
            self.sar_num as f64 / self.sar_dem as f64
        } else {
            1.0
        };
        (self.height as f64 / self.width as f64) * sar
    }
}

pub struct RawFrame {
    pub index: u64,
    pub pts: f64,
    pub frame: Video,
}

/// Öffnet die Datei, sucht den Videostream und liefert Metadaten + Input-Handle.
pub fn open(path: &Path) -> Result<(VideoInfo, Input), String> {
    let ictx = ffmpeg_next::format::input(path)
        .map_err(|e| format!("kann {} nicht öffnen: {}", path.display(), e))?;

    let stream = ictx
        .streams()
        .best(Type::Video)
        .ok_or_else(|| "kein Videostream gefunden".to_string())?;

    let mut decoder = ffmpeg_next::codec::context::Context::from_parameters(stream.parameters())
        .map_err(|e| format!("Codec-Kontext: {}", e))?
        .decoder()
        .video()
        .map_err(|e| format!("Decoder öffnen: {}", e))?;

    let w = decoder.width();
    let h = decoder.height();
    let sar = decoder.aspect_ratio();
    let fps = detect_fps(&stream, &mut decoder);

    let duration = {
        let tb = stream.time_base();
        let d = stream.duration();
        if d > 0 && tb.denominator() > 0 {
            Some(d as f64 * tb.numerator() as f64 / tb.denominator() as f64)
        } else {
            None
        }
    };

    let info = VideoInfo {
        width: w.max(1),
        height: h.max(1),
        sar_num: sar.numerator().max(0) as u32,
        sar_dem: sar.denominator().max(0) as u32,
        fps,
        duration,
    };

    Ok((info, ictx))
}

fn detect_fps(stream: &ffmpeg_next::format::stream::Stream, decoder: &mut ffmpeg_next::codec::decoder::Video) -> f64 {
    // 1) avg_frame_rate des Containers (bevorzugt)
    let afr = stream.avg_frame_rate();
    if afr.denominator() > 0 && afr.numerator() > 0 && afr.denominator() <= 1000 && afr.numerator() <= 1000 {
        return afr.numerator() as f64 / afr.denominator() as f64;
    }
    // 2) codec frame_rate
    if let Some(fr) = decoder.frame_rate() {
        if fr.denominator() > 0 && fr.numerator() > 0 && fr.denominator() <= 1000 && fr.numerator() <= 1000 {
            return fr.numerator() as f64 / fr.denominator() as f64;
        }
    }
    // 3) time_base
    let tb = stream.time_base();
    if tb.numerator() > 0 && tb.denominator() > 0 && tb.numerator() <= 1000 {
        let r = tb.denominator() as f64 / tb.numerator() as f64;
        if r > 0.5 && r < 240.0 {
            return r;
        }
    }
    25.0
}

/// Startet den Decoder-Thread. Der Thread beendet sich bei EOF oder wenn `stop`
/// gesetzt ist bzw. der Kanal geschlossen wird (Sender::send schlägt fehl).
pub fn spawn_decoder(
    ictx: Input,
    tx: Sender<RawFrame>,
    stop: Arc<AtomicBool>,
    stats: Arc<Stats>,
) -> thread::JoinHandle<()> {
    thread::Builder::new()
        .name("decoder".into())
        .spawn(move || decode_loop(ictx, tx, stop, stats))
        .expect("decoder thread spawn")
}

fn decode_loop(mut ictx: Input, tx: Sender<RawFrame>, stop: Arc<AtomicBool>, stats: Arc<Stats>) {
    // Stream-Referenzen und Decoder in einem eigenen Block beschaffen, damit die
    // (immutable) Borrows enden, bevor ictx.packets() (&mut) verwendet wird.
    let (stream_index, mut decoder, fps) = {
        let stream_iter = ictx.streams();
        let stream = match stream_iter.best(Type::Video) {
            Some(s) => s,
            None => return,
        };
        let index = stream.index();
        let mut decoder = match ffmpeg_next::codec::context::Context::from_parameters(stream.parameters()) {
            Ok(c) => match c.decoder().video() {
                Ok(v) => v,
                Err(_) => return,
            },
            Err(_) => return,
        };
        let fps = detect_fps(&stream, &mut decoder);
        (index, decoder, fps)
    };

    let mut packets = ictx.packets();
    let mut index: u64 = 0;

    'outer: while !stop.load(Ordering::Relaxed) {
        match packets.next() {
            Some((stream, packet)) => {
                if stream.index() != stream_index {
                    continue;
                }
                let t0 = Instant::now();
                if let Err(e) = decoder.send_packet(&packet) {
                    if e == FfmpegError::Eof {
                        break;
                    }
                    continue; // sonst: Paket überspringen
                }
                // Alle Frames zu diesem Paket abholen. FFmpeg dekodiert in
                // send_packet; die Paketzeit wird kumulativ auf die Frames
                // verteilt (Frame k bekommt die Zeit seit Frame k-1).
                let mut prev = Duration::ZERO;
                loop {
                    let mut out = Video::empty();
                    match decoder.receive_frame(&mut out) {
                        Ok(()) => {
                            let now = Instant::now();
                            let dt = now.duration_since(t0) - prev;
                            prev = now.duration_since(t0);
                            let pts = index as f64 / fps;
                            let raw = RawFrame { index, pts, frame: out };
                            index += 1;
                            stats
                                .decode_ns
                                .fetch_add(dt.as_nanos() as u64, Ordering::Relaxed);
                            stats.decoded.fetch_add(1, Ordering::Relaxed);
                            let tq = Instant::now();
                            if tx.send(raw).is_err() {
                                break 'outer; // Kanal geschlossen → Ende
                            }
                            let qw = tq.elapsed().as_nanos() as u64;
                            stats.queue_wait_ns.fetch_add(qw, Ordering::Relaxed);
                            stats.queue_wait_count.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(_) => break, // EAGAIN oder Fehler → nächstes Paket
                    }
                }
            }
            None => break,
        }
    }

    // Decoder leeren (Frames am Ende des Streams)
    if !stop.load(Ordering::Relaxed) {
        let _ = decoder.send_eof();
        loop {
            let mut out = Video::empty();
            let t0 = Instant::now();
            match decoder.receive_frame(&mut out) {
                Ok(()) => {
                    let pts = index as f64 / fps;
                    let raw = RawFrame { index, pts, frame: out };
                    index += 1;
                    stats
                        .decode_ns
                        .fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    stats.decoded.fetch_add(1, Ordering::Relaxed);
                    let tq = Instant::now();
                    if tx.send(raw).is_err() {
                        break;
                    }
                    stats
                        .queue_wait_ns
                        .fetch_add(tq.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    stats.queue_wait_count.fetch_add(1, Ordering::Relaxed);
                }
                Err(_) => break,
            }
        }
    }

    // tx wird gedroppt → Kanal geschlossen → Worker sehen das Ende
}
