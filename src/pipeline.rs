//! Pipeline (Auftrag §5–§11, §25):
//!
//! ```text
//! Decoder → Frame Queue → Worker × N → Ready Queue → Master Clock → stdout
//! ```
//!
//! - Die Frame-Queue ist begrenzt (kein unendliches RAM-Wachstum).
//! - Worker rendern parallel; Ergebnisse werden über eine geordnete Ready-Queue
//!   (BTreeMap nach Frame-Index) zusammengeführt. Auch diese Queue ist begrenzt
//!   und bremst die Worker per Backpressure — sonst rendern sie das ganze Video
//!   in den Speicher, weil die Master Clock nur wenige Frames pro Sekunde abholt.
//! - Nur der Output-Thread schreibt nach stdout.
//! - Die Master Clock entscheidet, welcher Frame angezeigt wird; überholte
//!   Frames werden verworfen (Frame Dropping) — der Renderer kann die
//!   Videogeschwindigkeit niemals verlangsamen.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::Receiver;

use crate::ansi::ColorMode;
use crate::clock::Clock;
use crate::decoder::RawFrame;
use crate::render::{self, RendererKind};
use crate::stats::Stats;
use crate::terminal::{self, TermSize};

/// Ziel-Layout in Bildpixeln (die Größe, auf die skaliert wird).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub pw: u32,
    pub ph: u32,
}

impl Layout {
    pub fn valid(&self) -> bool {
        self.pw > 0 && self.ph > 0
    }

    pub fn text_rows(&self, kind: RendererKind) -> u32 {
        match kind {
            RendererKind::HalfBlock => (self.ph / 2).max(1),
            RendererKind::Pixel => self.ph.max(1),
        }
    }
}

/// Berechnet das Layout aus Terminalgröße, Seitenverhältnis und Renderer.
///
/// Zeichenzellen sind ~2× so hoch wie breit. Der HalfBlock-Renderer packt
/// 2 Pixel pro Zelle und kompensiert das; der Pixel-Renderer braucht den
/// klassischen Faktor 0.5 (wie der Python-Prototyp).
pub fn compute_layout(
    term: TermSize,
    aspect: f64,
    kind: RendererKind,
    width: Option<u32>,
    height: Option<u32>,
    aspect_factor: f64,
    tty: bool,
) -> Layout {
    let cols = if tty {
        width.unwrap_or(term.cols).min(term.cols).max(1)
    } else {
        width.unwrap_or(term.cols).max(1)
    };
    let rows_avail = if tty { term.rows } else { height.unwrap_or(term.rows) }.max(1);

    let mult = match kind {
        RendererKind::HalfBlock => aspect_factor,
        RendererKind::Pixel => aspect_factor * 0.5,
    };

    let mut ph = (cols as f64 * aspect * mult).round() as u32;
    let max_ph = match kind {
        RendererKind::HalfBlock => rows_avail.saturating_mul(2),
        RendererKind::Pixel => rows_avail,
    };
    if ph > max_ph {
        ph = max_ph;
    }
    if kind == RendererKind::HalfBlock {
        ph &= !1; // gerade machen
    }
    let min_ph = match kind {
        RendererKind::HalfBlock => 2,
        RendererKind::Pixel => 1,
    };
    Layout {
        pw: cols,
        ph: ph.max(min_ph),
    }
}

// --- Ready-Queue (geordnet nach Frame-Index) ---

pub struct ReadyFrame {
    pub index: u64,
    /// Zeitstempel (Auftrag §10: Frame { index, timestamp, ... }) — wird für
    /// spätere Erweiterungen (PTS-basierte Clock, Audio) mitgeführt.
    #[allow(dead_code)]
    pub pts: f64,
    /// Frame-Generation: Nach einem Sprung (Seek) ist alles davor veraltet.
    pub gen: u64,
    pub buf: Vec<u8>,
}

pub struct ReadyMap {
    map: Mutex<BTreeMap<u64, ReadyFrame>>,
    cond: Condvar,
    /// Maximale Anzahl fertig gerenderter Frames, die auf die Anzeige warten.
    /// Ohne diese Grenze laufen die Worker dem Decoder und der Master Clock
    /// unbegrenzt voraus: jedes gerenderte ANSI-Bild bleibt bis zu seinem
    /// Anzeigezeitpunkt im Speicher (bei 320×100 Zellen ≈ 193 KB pro Frame).
    cap: usize,
}

impl ReadyMap {
    pub fn new(cap: usize) -> ReadyMap {
        ReadyMap {
            map: Mutex::new(BTreeMap::new()),
            cond: Condvar::new(),
            cap: cap.max(1),
        }
    }

    /// Legt einen fertig gerenderten Frame ab und übt dabei Backpressure aus:
    /// Ist die Queue voll, blockiert der Aufrufer, bis der Output-Thread einen
    /// Frame entnimmt. Dadurch kommt der Decoder über die begrenzte Frame-Queue
    /// zum Stehen, statt das ganze Video in den Speicher zu rendern.
    ///
    /// Ausnahme: Ein Frame, der älter ist als der älteste wartende Frame, wird
    /// immer aufgenommen. Das ist der Frame, den die Uhr als nächsten braucht —
    /// würde er abgewiesen, während alle wartenden Frames in der Zukunft liegen,
    /// käme die Pipeline zum Stillstand (Deadlock).
    ///
    /// Gibt `Some(frame)` zurück, wenn der Frame wegen `stop` nicht mehr
    /// aufgenommen wurde (der Aufrufer gibt dann den Buffer zurück).
    pub fn insert(&self, f: ReadyFrame, stop: &AtomicBool) -> Option<ReadyFrame> {
        loop {
            if stop.load(Ordering::Relaxed) {
                return Some(f);
            }
            let mut g = self.map.lock().unwrap();
            let oldest = g.keys().next().copied();
            if g.len() < self.cap || oldest.map_or(true, |o| f.index < o) {
                // Unter demselben Index kann ein Frame einer neueren Generation
                // liegen (nach einem Sprung) — dann gewinnt der neuere.
                let keep = g.get(&f.index).map_or(true, |e| e.gen <= f.gen);
                if keep {
                    g.insert(f.index, f);
                }
                drop(g);
                self.cond.notify_all();
                return None;
            }
            // Kurz (statt unbegrenzt) warten, damit `stop` zuverlässig
            // bemerkt wird und der Thread beim Beenden nicht hängt.
            let _ = self.cond.wait_timeout(g, Duration::from_millis(20));
        }
    }

    /// Entnimmt den neuesten Frame der Generation `gen` mit `index <= target`.
    /// Ältere Frames werden verworfen (Frame Dropping) und deren Buffer zur
    /// Wiederverwendung zurückgegeben; Frames älterer Generationen (vor einem
    /// Sprung) fliegen ebenfalls raus.
    /// Rückgabe: (angezeigter Frame, verworfene Frames).
    pub fn pop_newest_upto(&self, gen: u64, target: u64) -> (Option<ReadyFrame>, Vec<ReadyFrame>) {
        let mut g = self.map.lock().unwrap();
        let mut dropped = Vec::new();
        purge_stale(&mut g, gen, &mut dropped);
        let newest = match g.range(..=target).next_back() {
            Some((&k, _)) => k,
            None => return (None, dropped),
        };
        let keys: Vec<u64> = g.range(..=newest).map(|(k, _)| *k).collect();
        let mut keep = None;
        for k in keys {
            if let Some(f) = g.remove(&k) {
                if k == newest {
                    keep = Some(f);
                } else {
                    dropped.push(f);
                }
            }
        }
        drop(g);
        // Platz für blockierte Worker (Backpressure)
        self.cond.notify_all();
        (keep, dropped)
    }

    /// Entnimmt den ältesten Frame (unthrottled-Modus).
    pub fn pop_oldest(&self, gen: u64) -> Option<ReadyFrame> {
        let mut g = self.map.lock().unwrap();
        let mut ignored = Vec::new();
        purge_stale(&mut g, gen, &mut ignored);
        let f = if let Some((&k, _)) = g.iter().next() {
            g.remove(&k)
        } else {
            None
        };
        drop(g);
        if f.is_some() {
            self.cond.notify_all();
        }
        f
    }

    /// Aktuelle Anzahl wartender Frames (Diagnose/Tests).
    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.map.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.lock().unwrap().is_empty()
    }

    /// Wartet bis zu `dur`, außer ein Frame kommt früher.
    pub fn wait(&self, dur: Duration) {
        let _ = self.cond.wait_timeout(self.map.lock().unwrap(), dur);
    }
}

/// Entfernt alle Frames, deren Generation nicht mehr aktuell ist (Sprünge).
fn purge_stale(
    map: &mut BTreeMap<u64, ReadyFrame>,
    gen: u64,
    out: &mut Vec<ReadyFrame>,
) {
    let stale: Vec<u64> = map
        .iter()
        .filter(|(_, f)| f.gen != gen)
        .map(|(k, _)| *k)
        .collect();
    for k in stale {
        if let Some(f) = map.remove(&k) {
            out.push(f);
        }
    }
}

// --- Buffer-Pool (Wiederverwendung der Ausgabe-Buffer) ---

pub struct BufPool {
    pool: Mutex<Vec<Vec<u8>>>,
    max: usize,
}

impl BufPool {
    pub fn new(max: usize) -> BufPool {
        BufPool {
            pool: Mutex::new(Vec::with_capacity(max)),
            max: max.max(1),
        }
    }

    pub fn checkout(&self) -> Vec<u8> {
        self.pool.lock().unwrap().pop().unwrap_or_default()
    }

    pub fn give_back(&self, mut v: Vec<u8>) {
        v.clear();
        let mut g = self.pool.lock().unwrap();
        if g.len() < self.max {
            g.push(v);
        }
    }
}

// --- Worker ---

pub fn worker_loop(
    rx: Receiver<RawFrame>,
    layout: Arc<Mutex<Layout>>,
    ready: Arc<ReadyMap>,
    pool: Arc<BufPool>,
    kind: RendererKind,
    mode: ColorMode,
    stop: Arc<AtomicBool>,
    stats: Arc<Stats>,
    ctl: Arc<crate::decoder::Control>,
) {
    use ffmpeg_next::format::Pixel;
    use ffmpeg_next::software::scaling::{Context as ScaleCtx, Flags};
    use ffmpeg_next::util::frame::video::Video;

    let mut scaler_key: Option<(Pixel, u32, u32, u32, u32)> = None;
    let mut scaler: Option<ScaleCtx> = None;
    let mut rgb = Video::empty();

    while let Ok(raw) = rx.recv() {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        // Nach einem Sprung sind bereits dekodierte Frames veraltet: nicht
        // rendern, sondern verwerfen.
        if raw.gen != ctl.generation() {
            continue;
        }
        let lay = *layout.lock().unwrap();
        if !lay.valid() {
            continue;
        }
        let fmt = raw.frame.format();
        let (fw, fh) = (raw.frame.width(), raw.frame.height());
        let key = (fmt, fw, fh, lay.pw, lay.ph);
        if scaler_key != Some(key) {
            scaler_key = Some(key);
            scaler = match ScaleCtx::get(fmt, fw, fh, Pixel::RGB24, lay.pw, lay.ph, Flags::BILINEAR) {
                Ok(c) => Some(c),
                Err(_) => None,
            };
        }
        let s = match scaler.as_mut() {
            Some(s) => s,
            None => continue,
        };
        if s.run(&raw.frame, &mut rgb).is_err() {
            rgb = Video::empty();
            if s.run(&raw.frame, &mut rgb).is_err() {
                continue;
            }
        }

        let stride = rgb.stride(0);
        let data = rgb.data(0);

        let mut buf = pool.checkout();
        buf.clear();
        if buf.capacity() == 0 {
            let est = (lay.pw as usize) * (lay.ph as usize) * 3 + 64;
            buf.reserve(est);
        }
        let t0 = Instant::now();
        render::render_frame(kind, data, lay.pw, stride, mode, &mut buf);
        stats
            .render_ns
            .fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);

        let overflow = ready.insert(
            ReadyFrame {
                index: raw.index,
                pts: raw.pts,
                gen: raw.gen,
                buf,
            },
            &stop,
        );
        if let Some(f) = overflow {
            // Abbruch (q/Ctrl+C, --frames): Buffer zurückgeben und Worker beenden.
            pool.give_back(f.buf);
            break;
        }
        stats.rendered.fetch_add(1, Ordering::Relaxed);
    }
}

// --- Eingabe (Tastatur) ---

/// Tastenkürzel während der Wiedergabe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Quit,
    Pause,
    SeekBack,
    SeekForward,
    SpeedUp,
    SpeedDown,
}

/// Sprungweite der Pfeiltasten links/rechts in Sekunden.
pub const SEEK_STEP: f64 = 10.0;

/// Wertet stdin-Bytes aus. Unvollständige Escape-Sequenzen (die z. B. durch
/// read()-Grenzen zerteilt werden) bleiben im Puffer, bis der Rest ankommt.
pub fn parse_keys(buf: &mut Vec<u8>) -> Vec<Key> {
    let mut keys = Vec::new();
    let mut i = 0usize;
    while i < buf.len() {
        match buf[i] {
            0x1b => {
                // Pfeiltasten: ESC [ A/B/C/D (bzw. ESC O ... in manchen Terminals)
                if i + 1 >= buf.len() {
                    break;
                }
                let intro = buf[i + 1];
                if intro != b'[' && intro != b'O' {
                    i += 2; // Alt+<Taste> o. Ä. → ignorieren
                    continue;
                }
                if i + 2 >= buf.len() {
                    break; // Sequenz noch unvollständig
                }
                match buf[i + 2] {
                    b'A' => keys.push(Key::SpeedUp),
                    b'B' => keys.push(Key::SpeedDown),
                    b'C' => keys.push(Key::SeekForward),
                    b'D' => keys.push(Key::SeekBack),
                    _ => {}
                }
                i += 3;
            }
            b'q' | b'Q' | 0x03 => {
                keys.push(Key::Quit);
                i += 1;
            }
            b' ' => {
                keys.push(Key::Pause);
                i += 1;
            }
            _ => i += 1,
        }
    }
    buf.drain(..i);
    keys
}

pub fn input_thread(
    stop: Arc<AtomicBool>,
    clock: Arc<Clock>,
    ctl: Arc<crate::decoder::Control>,
    duration: Option<f64>,
) {
    let mut pending: Vec<u8> = Vec::with_capacity(64);
    let mut buf = [0u8; 32];
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let n = unsafe { libc::read(0, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::Interrupted {
                thread::sleep(Duration::from_millis(4));
            }
            continue;
        }
        if n == 0 {
            // kein Byte verfügbar (nicht-blockierend) oder EOF
            thread::sleep(Duration::from_millis(4));
            continue;
        }
        pending.extend_from_slice(&buf[..n as usize]);
        for key in parse_keys(&mut pending) {
            match key {
                Key::Quit => {
                    // q oder Ctrl+C → sofort beenden
                    stop.store(true, Ordering::SeqCst);
                    terminal::STOP.store(true, Ordering::SeqCst);
                    return;
                }
                Key::Pause => clock.toggle(),
                Key::SeekBack => seek(&clock, &ctl, -SEEK_STEP, duration),
                Key::SeekForward => seek(&clock, &ctl, SEEK_STEP, duration),
                Key::SpeedUp => {
                    clock.speed_up();
                }
                Key::SpeedDown => {
                    clock.speed_down();
                }
            }
        }
    }
}

/// Setzt die Uhr auf `pos + delta` (geklemmt an Anfang/Ende) und fordert beim
/// Decoder denselben Sprung an.
fn seek(clock: &Clock, ctl: &crate::decoder::Control, delta: f64, duration: Option<f64>) {
    let mut t = clock.pos() + delta;
    if let Some(d) = duration {
        t = t.min(d - 0.05);
    }
    let t = t.max(0.0);
    clock.seek_to(t);
    ctl.request_seek(t);
}

// --- Output-Loop (Master Clock) ---

#[allow(clippy::too_many_arguments)]
pub fn run_output(
    ready: Arc<ReadyMap>,
    pool: Arc<BufPool>,
    layout: Arc<Mutex<Layout>>,
    clock: Arc<Clock>,
    fps: f64,
    kind: RendererKind,
    stats: Arc<Stats>,
    stop: Arc<AtomicBool>,
    ctl: Arc<crate::decoder::Control>,
    args: &crate::cli::Args,
    term: TermSize,
    tty: bool,
    decoder_done: Arc<AtomicBool>,
    aspect: f64,
) {
    use crate::stats::Reporter;

    let mut reporter = Reporter::new();
    let mut cur_layout = *layout.lock().unwrap();
    let mut last_term = term;
    let mut last_size_check = Instant::now();
    let mut last_displayed: Option<u64> = None;
    let mut gen = ctl.generation();

    // Adaptive Qualität: Droprate über ein 2s-Fenster
    let mut adap_dropped: u64 = 0;
    let mut adap_total: u64 = 0;
    let mut adap_last_check = Instant::now();

    loop {
        if stop.load(Ordering::SeqCst) || terminal::STOP.load(Ordering::SeqCst) {
            break;
        }

        // Nach einem Sprung (Pfeiltasten) beginnt eine neue Frame-Generation:
        // alte Frames werden in pop_* verworfen, die Anzeige-Zeitachse wird auf
        // die neue Position gesetzt (sonst würde die Deadline der alten
        // Frame-Nummer weit in der Zukunft liegen und das Bild einfrieren).
        let cur_gen = ctl.generation();
        if cur_gen != gen {
            gen = cur_gen;
            last_displayed = None;
        }

        // --- Terminal-Resize erkennen (alle ~200 ms) ---
        let now = Instant::now();
        if now.duration_since(last_size_check) >= Duration::from_millis(200) {
            last_size_check = now;
            if let Some(ts) = terminal::size(1) {
                if ts != last_term {
                    last_term = ts;
                    let new_layout = compute_layout(
                        ts,
                        aspect,
                        kind,
                        args.width,
                        args.height,
                        args.aspect,
                        tty,
                    );
                    if new_layout != cur_layout {
                        *layout.lock().unwrap() = new_layout;
                        cur_layout = new_layout;
                        if args.benchmark {
                            eprintln!(
                                "[bench] resize → {}x{} Zellen ({}x{} px)",
                                ts.cols, ts.rows, new_layout.pw, new_layout.ph
                            );
                        }
                    }
                }
            }
        }

        // --- Adaptive Qualität ---
        if args.adaptive
            && now.duration_since(adap_last_check) >= Duration::from_secs(2)
            && cur_layout.pw > 40
            && cur_layout.ph > 20
        {
            adap_last_check = now;
            let total = adap_total.max(1);
            let rate = adap_dropped as f64 / total as f64;
            if rate > 0.15 {
                let pw = ((cur_layout.pw as f64) * 0.9) as u32;
                let ph = ((cur_layout.ph as f64) * 0.9) as u32;
                let mut nl = Layout { pw: pw.max(2), ph: ph.max(2) };
                if kind == RendererKind::HalfBlock {
                    nl.ph &= !1;
                }
                *layout.lock().unwrap() = nl;
                cur_layout = nl;
                eprintln!(
                    "[adaptive] Überlast (Droprate {:.0}%): Auflösung → {}x{} px",
                    rate * 100.0,
                    nl.pw,
                    nl.ph
                );
            }
            adap_dropped = 0;
            adap_total = 0;
        }

        // --- Frame auswählen (Master Clock) ---
        let pos = clock.pos();
        let target = (pos * fps) as u64;

        let (frame, dropped) = if args.unthrottled {
            // Ohne Uhr: ältesten Frame sofort anzeigen (Durchsatz messen)
            (ready.pop_oldest(gen), Vec::new())
        } else {
            ready.pop_newest_upto(gen, target)
        };

        stats
            .dropped
            .fetch_add(dropped.len() as u64, Ordering::Relaxed);
        adap_dropped += dropped.len() as u64;
        adap_total += dropped.len() as u64;
        // Verworfenen Buffer wiederverwenden (kein unnötiger RAM-Umsatz)
        for f in dropped {
            pool.give_back(f.buf);
        }

        if let Some(frame) = frame {
            let t0 = Instant::now();
            if terminal::write_stdout(&frame.buf).is_err() {
                break;
            }
            stats
                .write_ns
                .fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
            stats
                .out_bytes
                .fetch_add(frame.buf.len() as u64, Ordering::Relaxed);
            stats.displayed.fetch_add(1, Ordering::Relaxed);
            adap_total += 1;
            last_displayed = Some(frame.index);

            if let Some(mf) = args.max_frames {
                if stats.displayed() >= mf {
                    stop.store(true, Ordering::SeqCst);
                }
            }
            pool.give_back(frame.buf);
        }

        // --- Warten bis zum nächsten Frame-Deadline ---
        let next_index = last_displayed.map(|i| i + 1).unwrap_or(0);
        let deadline = clock.deadline_for(next_index, fps);
        let now = Instant::now();

        if args.unthrottled {
            if ready.is_empty() {
                ready.wait(Duration::from_millis(2));
            }
        } else if let Some(wait) = deadline.checked_duration_since(now) {
            if !wait.is_zero() {
                let cap = wait.min(Duration::from_millis(20));
                ready.wait(cap);
            }
        } else if ready.is_empty() {
            // Deadline bereits erreicht, aber kein Frame verfügbar (Decoder
            // hinkt) → kurz auf Frames warten statt busy-loopen.
            ready.wait(Duration::from_millis(3));
        }

        // --- Video-Ende (EOF) ---
        if decoder_done.load(Ordering::Relaxed) && ready.is_empty() {
            if args.unthrottled {
                // Ohne Uhr: sofort beenden, sobald alles angezeigt wurde
                break;
            }
            let now = Instant::now();
            let end = match last_displayed {
                Some(i) => clock.deadline_for(i + 1, fps),
                None => {
                    // kein Frame je angezeigt: nach kurzer Wartezeit beenden
                    if now.duration_since(reporter.started) > Duration::from_secs(1) {
                        break;
                    }
                    clock.deadline_for(0, fps)
                }
            };
            if now >= end {
                break;
            }
            let w = end.saturating_duration_since(now).min(Duration::from_millis(20));
            ready.wait(w);
        }

        // --- Periodischer Bericht ---
        reporter.periodic(&stats, fps, args.unthrottled, clock.pos(), clock.speed());
    }

    if args.benchmark {
        reporter.final_report(&stats, fps);
    } else {
        eprintln!(
            "show: {} Frames angezeigt, {} gedroppt, {:.2} s, {:.1} KB/s",
            stats.displayed(),
            stats.dropped(),
            reporter.started.elapsed().as_secs_f64(),
            stats.out_bytes() as f64 / 1024.0 / reporter.started.elapsed().as_secs_f64().max(1e-9)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_halfblock_matches_prototype() {
        // 16:9-Video, 80 Zeichen breit, HalfBlock
        // Prototyp: Höhe = 80 * (9/16) * 0.5 = 22.5 Zeilen
        // HalfBlock: 2 Pixel/Zelle → ph = 80 * 0.5625 = 45 px (gerade: 44)
        let term = TermSize { cols: 80, rows: 24 };
        let l = compute_layout(term, 9.0 / 16.0, RendererKind::HalfBlock, None, None, 1.0, true);
        assert_eq!(l.pw, 80);
        assert_eq!(l.ph, 44);
        assert_eq!(l.text_rows(RendererKind::HalfBlock), 22);
    }

    #[test]
    fn layout_pixel_matches_prototype() {
        let term = TermSize { cols: 80, rows: 24 };
        let l = compute_layout(term, 9.0 / 16.0, RendererKind::Pixel, None, None, 1.0, true);
        // Pixel: ph = 80 * 0.5625 * 0.5 = 22.5 → 23 (gerundet)
        assert_eq!(l.ph, 23);
    }

    #[test]
    fn layout_clamps_to_terminal_height() {
        let term = TermSize { cols: 40, rows: 10 };
        let l = compute_layout(term, 2.0, RendererKind::HalfBlock, None, None, 1.0, true);
        // ph = 40*2 = 80, aber max = 10*2 = 20
        assert_eq!(l.ph, 20);
        assert_eq!(l.text_rows(RendererKind::HalfBlock), 10);
    }

    fn frame(i: u64) -> ReadyFrame {
        ReadyFrame { index: i, pts: 0.0, gen: 0, buf: vec![i as u8] }
    }

    fn frame_gen(i: u64, gen: u64) -> ReadyFrame {
        ReadyFrame { index: i, pts: 0.0, gen, buf: vec![i as u8] }
    }

    fn no_stop() -> AtomicBool {
        AtomicBool::new(false)
    }

    #[test]
    fn ready_map_drops_stale_frames() {
        let m = ReadyMap::new(8);
        let s = no_stop();
        for i in 0..5u64 {
            assert!(m.insert(frame(i), &s).is_none());
        }
        // target = 3 → neuester Frame ≤ 3 ist 3, 0..2 werden gedroppt
        let (f, dropped) = m.pop_newest_upto(0, 3);
        assert_eq!(f.as_ref().map(|x| x.index), Some(3));
        assert_eq!(dropped.len(), 3);
        // 4 bleibt liegen
        assert!(!m.is_empty());
    }

    #[test]
    fn ready_map_when_target_below_all() {
        let m = ReadyMap::new(8);
        let s = no_stop();
        assert!(m.insert(frame(5), &s).is_none());
        let (f, dropped) = m.pop_newest_upto(0, 2);
        assert!(f.is_none());
        assert!(dropped.is_empty());
        assert!(!m.is_empty());
    }

    /// Kern des RAM-Fixes: eine volle Ready-Queue blockiert den Producer, bis
    /// der Output-Thread Frames entnimmt (Backpressure bis zum Decoder).
    #[test]
    fn ready_map_blocks_when_full() {
        let m = std::sync::Arc::new(ReadyMap::new(2));
        let s = no_stop();
        assert!(m.insert(frame(0), &s).is_none());
        assert!(m.insert(frame(1), &s).is_none());

        let done = std::sync::Arc::new(AtomicBool::new(false));
        let (m2, d2) = (m.clone(), done.clone());
        let h = std::thread::spawn(move || {
            let s = no_stop();
            m2.insert(frame(2), &s);
            d2.store(true, Ordering::SeqCst);
        });

        std::thread::sleep(Duration::from_millis(80));
        assert!(
            !done.load(Ordering::SeqCst),
            "insert muss blockieren, solange die Queue voll ist"
        );
        assert_eq!(m.len(), 2, "Queue darf die Kapazität nicht überschreiten");

        let (f, _dropped) = m.pop_newest_upto(0, 10);
        assert_eq!(f.map(|x| x.index), Some(1));
        h.join().unwrap();
        assert!(done.load(Ordering::SeqCst), "nach dem Entnehmen muss insert weiterlaufen");
        assert_eq!(m.len(), 1);
    }

    /// Ein Frame, der älter ist als alles Wartende, muss auch bei voller Queue
    /// hinein — sonst wartet die Uhr auf genau diesen Frame (Deadlock).
    #[test]
    fn ready_map_accepts_older_frame_when_full() {
        let m = ReadyMap::new(2);
        let s = no_stop();
        assert!(m.insert(frame(5), &s).is_none());
        assert!(m.insert(frame(6), &s).is_none());
        assert!(m.insert(frame(4), &s).is_none(), "älterer Frame darf nicht blockieren");
        assert_eq!(m.len(), 3);
    }

    /// Nach einem Sprung dürfen Frames der alten Generation nicht mehr
    /// angezeigt werden, auch wenn sie noch in der Queue liegen.
    #[test]
    fn ready_map_drops_frames_of_older_generation() {
        let m = ReadyMap::new(8);
        let s = no_stop();
        assert!(m.insert(frame_gen(10, 0), &s).is_none());
        assert!(m.insert(frame_gen(11, 0), &s).is_none());
        assert!(m.insert(frame_gen(200, 1), &s).is_none());

        let (f, dropped) = m.pop_newest_upto(1, 199);
        assert!(f.is_none(), "Frames der alten Generation dürfen nicht erscheinen");
        assert_eq!(dropped.len(), 2);
        assert_eq!(m.len(), 1);

        let (f, dropped) = m.pop_newest_upto(1, 200);
        assert_eq!(f.map(|x| x.index), Some(200));
        assert!(dropped.is_empty());
    }

    #[test]
    fn ready_map_insert_stops_when_requested() {
        let m = ReadyMap::new(1);
        let s = no_stop();
        assert!(m.insert(frame(0), &s).is_none());
        let stop = AtomicBool::new(true);
        let back = m.insert(frame(1), &stop);
        assert_eq!(back.map(|f| f.index), Some(1), "abgebrochener Frame muss zurückkommen");
        assert_eq!(m.len(), 1);
    }

    // --- Tastatur ---

    #[test]
    fn parse_keys_maps_arrows_and_space() {
        let mut buf = b"\x1b[A\x1b[B\x1b[D\x1b[C q".to_vec();
        assert_eq!(
            parse_keys(&mut buf),
            vec![
                Key::SpeedUp,
                Key::SpeedDown,
                Key::SeekBack,
                Key::SeekForward,
                Key::Pause,
                Key::Quit
            ]
        );
        assert!(buf.is_empty(), "verarbeitete Bytes müssen aus dem Puffer verschwinden");
    }

    /// Escape-Sequenzen können durch read()-Grenzen zerteilt werden.
    #[test]
    fn parse_keys_waits_for_incomplete_escape_sequence() {
        let mut buf = vec![0x1b];
        assert!(parse_keys(&mut buf).is_empty());
        assert_eq!(buf, vec![0x1b], "unvollständige Sequenz muss im Puffer bleiben");

        buf.push(b'[');
        assert!(parse_keys(&mut buf).is_empty());
        assert_eq!(buf.len(), 2);

        buf.push(b'C');
        assert_eq!(parse_keys(&mut buf), vec![Key::SeekForward]);
        assert!(buf.is_empty());
    }

    #[test]
    fn parse_keys_ignores_unknown_sequences() {
        let mut buf = b"\x1b[Zx\x1bOA".to_vec();
        assert_eq!(parse_keys(&mut buf), vec![Key::SpeedUp]);
        assert!(buf.is_empty());
    }
}
