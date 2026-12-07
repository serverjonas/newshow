//! Decoder: FFmpeg-Anbindung (ffmpeg-next, in-process).
//!
//! Der Decoder läuft in einem eigenen Thread, dekodiert so schnell wie möglich
//! und schiebt Frames in eine begrenzte Queue. Die Master Clock entscheidet,
//! welche Frames tatsächlich angezeigt werden (Frame Dropping passiert später).
//!
//! Sprünge (`Control::request_seek`) führt nur dieser Thread aus, weil er das
//! `AVFormatContext` besitzt. Jeder Sprung erhöht die Frame-Generation; alles,
//! was vor dem Sprung dekodiert wurde, ist damit veraltet und wird in der
//! Pipeline verworfen.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use crossbeam_channel::{SendTimeoutError, Sender};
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
    /// Generation des Frames (siehe `Control::generation`).
    pub gen: u64,
    pub frame: Video,
}

/// Steuerkanal von der Eingabe-Schleife zum Decoder-Thread.
///
/// Suchen (`seek`) können nur dort ausgeführt werden, wo das `AVFormatContext`
/// liegt; der Rest des Programms bekommt hier nur eine Anforderung.
pub struct Control {
    seek: Mutex<Option<f64>>,
    gen: AtomicU64,
}

impl Control {
    pub fn new() -> Control {
        Control {
            seek: Mutex::new(None),
            gen: AtomicU64::new(0),
        }
    }

    /// Fordert einen Sprung auf `t` Sekunden an. Bereits dekodierte/gerenderte
    /// Frames gehören damit zu einer alten Generation und werden verworfen.
    pub fn request_seek(&self, t: f64) {
        *self.seek.lock().unwrap() = Some(t.max(0.0));
        self.gen.fetch_add(1, Ordering::SeqCst);
    }

    pub fn seek_pending(&self) -> bool {
        self.seek.lock().unwrap().is_some()
    }

    fn take_seek(&self) -> Option<f64> {
        self.seek.lock().unwrap().take()
    }

    /// Aktuelle Generation — Frames mit anderer Generation sind veraltet.
    pub fn generation(&self) -> u64 {
        self.gen.load(Ordering::SeqCst)
    }
}

impl Default for Control {
    fn default() -> Self {
        Control::new()
    }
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
    ctl: Arc<Control>,
) -> thread::JoinHandle<()> {
    thread::Builder::new()
        .name("decoder".into())
        .spawn(move || decode_loop(ictx, tx, stop, stats, ctl))
        .expect("decoder thread spawn")
}

enum SendOutcome {
    Sent,
    /// Kanal geschlossen oder `stop` gesetzt → Decoder beenden.
    Done,
    /// Ein Seek steht an; der übergebene Frame ist damit veraltet.
    Seek,
}

/// Schickt einen Frame in die Frame-Queue und übt dabei Backpressure aus.
///
/// Das Warten ist bewusst kurz (statt unbegrenzt), damit der Decoder auch bei
/// voller Queue auf Abbruch und Sprungwünsche reagieren kann: blockiert er in
/// einer vollen Queue, könnte ein Seek im Pausenzustand nie ausgeführt werden.
fn send_frame(
    tx: &Sender<RawFrame>,
    mut raw: RawFrame,
    stop: &AtomicBool,
    ctl: &Control,
) -> SendOutcome {
    loop {
        match tx.send_timeout(raw, Duration::from_millis(20)) {
            Ok(()) => return SendOutcome::Sent,
            Err(SendTimeoutError::Timeout(f)) => {
                raw = f;
                if stop.load(Ordering::Relaxed) {
                    return SendOutcome::Done;
                }
                if ctl.seek_pending() {
                    return SendOutcome::Seek;
                }
            }
            Err(SendTimeoutError::Disconnected(_)) => return SendOutcome::Done,
        }
    }
}

fn decode_loop(
    mut ictx: Input,
    tx: Sender<RawFrame>,
    stop: Arc<AtomicBool>,
    stats: Arc<Stats>,
    ctl: Arc<Control>,
) {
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

    let mut index: u64 = 0;
    let mut gen = ctl.generation();
    let mut eof_sent = false;

    'outer: loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }

        // Sprung ausführen — hier ist der Paket-Iterator (und damit die
        // &mut-Leihe auf ictx) garantiert beendet.
        if let Some(t) = ctl.take_seek() {
            // `..` = voller Zeitbereich; FFmpeg landet auf dem Keyframe davor.
            // Ein fehlgeschlagener Seek (Format ohne Seek-Support) wird still
            // übergangen, damit die Wiedergabe weiterläuft.
            if ictx.seek((t * 1_000_000.0) as i64, ..).is_ok() {
                decoder.flush();
            }
            // Auch wenn das Format kein Seek unterstützt: Position und
            // Generation übernehmen, damit die Pipeline konsistent bleibt.
            index = (t * fps).round() as u64;
            gen = ctl.generation();
            eof_sent = false;
            continue;
        }

        let mut abort = false;
        {
            let mut packets = ictx.packets();
            while let Some((stream, packet)) = packets.next() {
                if stop.load(Ordering::Relaxed) {
                    break 'outer;
                }
                if stream.index() != stream_index {
                    continue;
                }
                if let Err(e) = decoder.send_packet(&packet) {
                    if e == FfmpegError::Eof {
                        break;
                    }
                    continue; // sonst: Paket überspringen
                }
                match pull_frames(&mut decoder, &mut index, gen, fps, &tx, &stats, &stop, &ctl) {
                    Pull::Ok => {}
                    Pull::Done => break 'outer,
                    Pull::Seek => {
                        abort = true;
                        break;
                    }
                }
                if abort {
                    break;
                }
                // Sprungwünsche werden zwischen zwei Paketen ausgeführt. Ohne
                // diese Prüfung würde der Decoder erst am Dateiende wieder an
                // den Schleifenkopf kommen und den Sprung nie bemerken.
                if ctl.seek_pending() {
                    abort = true;
                    break;
                }
            }
        }

        if abort {
            continue; // oben wird der Sprung ausgeführt
        }

        // Paketquelle erschöpft: Decoder leeren und Restframes abholen.
        if !eof_sent {
            eof_sent = true;
            let _ = decoder.send_eof();
            match pull_frames(&mut decoder, &mut index, gen, fps, &tx, &stats, &stop, &ctl) {
                Pull::Done => break 'outer,
                Pull::Seek | Pull::Ok => continue,
            }
        }

        break;
    }

    // tx wird gedroppt → Kanal geschlossen → Worker sehen das Ende
}

enum Pull {
    Ok,
    Done,
    Seek,
}

/// Holt alle aktuell verfügbaren Frames aus dem Decoder und liefert sie ein.
#[allow(clippy::too_many_arguments)]
fn pull_frames(
    decoder: &mut ffmpeg_next::codec::decoder::Video,
    index: &mut u64,
    gen: u64,
    fps: f64,
    tx: &Sender<RawFrame>,
    stats: &Stats,
    stop: &AtomicBool,
    ctl: &Control,
) -> Pull {
    loop {
        let mut out = Video::empty();
        let t0 = Instant::now();
        match decoder.receive_frame(&mut out) {
            Ok(()) => {
                stats
                    .decode_ns
                    .fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                let pts = *index as f64 / fps;
                let raw = RawFrame {
                    index: *index,
                    pts,
                    gen,
                    frame: out,
                };
                *index += 1;
                stats.decoded.fetch_add(1, Ordering::Relaxed);
                let tq = Instant::now();
                let outcome = send_frame(tx, raw, stop, ctl);
                stats
                    .queue_wait_ns
                    .fetch_add(tq.elapsed().as_nanos() as u64, Ordering::Relaxed);
                stats.queue_wait_count.fetch_add(1, Ordering::Relaxed);
                match outcome {
                    SendOutcome::Sent => {}
                    SendOutcome::Done => return Pull::Done,
                    SendOutcome::Seek => return Pull::Seek,
                }
            }
            Err(_) => return Pull::Ok, // EAGAIN oder Fehler → nächstes Paket
        }
    }
}
