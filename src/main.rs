//! show — hochperformanter Terminal-Videoplayer in Rust.
//!
//! Video → Decoder (FFmpeg) → Frame Queue → Worker × N → Ready Queue
//! → Master Clock → ANSI-Ausgabe → stdout.
//!
//! Die Bildausgabe besteht ausschließlich aus Terminalzeichen + ANSI-Escapes
//! (keine Grafikprotokolle). Die Master Clock bestimmt die Wiedergabegeschwindigkeit;
//! der Renderer kann das Video niemals verlangsamen (Frame Dropping).

mod ansi;
mod cli;
mod clock;
mod decoder;
mod pipeline;
mod render;
mod stats;
mod terminal;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use cli::Args;
use pipeline::compute_layout;
use terminal::TermSize;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args = match cli::parse(args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("show: {e}");
            cli::print_help();
            std::process::exit(2);
        }
    };

    if let Err(e) = ffmpeg_next::init() {
        eprintln!("show: FFmpeg-Initialisierung fehlgeschlagen: {e}");
        std::process::exit(1);
    }

    let code = run(&args);
    std::process::exit(code);
}

fn run(args: &Args) -> i32 {
    let stdout_tty = terminal::is_tty(1);
    let stdin_tty = terminal::is_tty(0);
    terminal::install_signal_handlers();

    // Rohmodus + Alt-Screen nur bei echtem Terminal
    let _raw = if stdout_tty && stdin_tty {
        match terminal::RawMode::enter(0) {
            Ok(r) => Some(r),
            Err(_) => None,
        }
    } else {
        None
    };

    if stdout_tty {
        let _ = terminal::write_stdout(terminal::ENTER_ALT);
        let _ = terminal::write_stdout(terminal::HIDE_CURSOR);
        let _ = terminal::write_stdout(b"\x1b[2J\x1b[H");
    }

    let result = std::panic::catch_unwind(|| play(args, stdout_tty));

    if stdout_tty {
        let _ = terminal::write_stdout(terminal::SHOW_CURSOR);
        let _ = terminal::write_stdout(terminal::LEAVE_ALT);
    }

    match result {
        Ok(code) => code,
        Err(_) => {
            eprintln!("show: interner Fehler — Terminal wurde wiederhergestellt");
            1
        }
    }
}

fn play(args: &Args, tty: bool) -> i32 {
    // --- Video öffnen ---
    let (info, ictx) = match decoder::open(&args.video) {
        Ok(x) => x,
        Err(e) => {
            eprintln!("show: {e}");
            return 1;
        }
    };
    let fps = args.fps.unwrap_or(info.fps);
    if !(fps > 0.5 && fps < 500.0) {
        eprintln!("show: ungültige Framerate {fps}");
        return 1;
    }

    // --- Layout ---
    let term = if tty {
        terminal::size(1).unwrap_or(TermSize { cols: 80, rows: 24 })
    } else {
        TermSize {
            cols: args.width.unwrap_or(80),
            rows: args.height.unwrap_or(24),
        }
    };
    let layout = compute_layout(term, info.aspect(), args.renderer, args.width, args.height, args.aspect, tty);
    let rows = layout.text_rows(args.renderer);

    eprintln!(
        "show: {}x{} @ {:.3} fps (SAR {}:{}) → {}x{} Zellen = {}x{} px, Renderer {}, Farbe {}",
        info.width,
        info.height,
        fps,
        info.sar_num,
        info.sar_dem,
        layout.pw,
        rows,
        layout.pw,
        layout.ph,
        args.renderer.name(),
        args.color.name(),
    );
    if let Some(d) = info.duration {
        eprintln!("show: Laufzeit {:.1} s, ~{} Frames", d, (d * fps) as u64);
    }

    let workers = args.workers.unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map(|n| n.get().clamp(1, 8))
            .unwrap_or(2)
    });

    // --- Pipeline aufbauen ---
    let layout = Arc::new(std::sync::Mutex::new(layout));
    let stop = Arc::new(AtomicBool::new(false));
    let stats = Arc::new(stats::Stats::new());
    let (tx, rx) = crossbeam_channel::bounded(args.queue.max(2));
    // Fertig gerenderte Frames warten hier auf ihren Anzeigezeitpunkt. Die
    // Queue ist begrenzt (Buffer ≈ --queue Frames + je ein Frame pro Worker):
    // ist sie voll, blockieren die Worker, die Frame-Queue zum Decoder füllt
    // sich und das Dekodieren kommt zum Stehen, statt RAM zu verbrauchen.
    let pool = Arc::new(pipeline::BufPool::new(args.queue + workers));
    let ready = Arc::new(pipeline::ReadyMap::new(args.queue + workers));
    // Steuerkanal zum Decoder (Sprung-Anforderungen aus den Pfeiltasten).
    let ctl = Arc::new(decoder::Control::new());

    let dec_handle = decoder::spawn_decoder(ictx, tx, stop.clone(), stats.clone(), ctl.clone());

    let renderer_kind = args.renderer;
    let color_mode = args.color;
    let mut worker_handles = Vec::new();
    for i in 0..workers {
        let rx = rx.clone();
        let layout = layout.clone();
        let ready = ready.clone();
        let pool = pool.clone();
        let stop = stop.clone();
        let stats = stats.clone();
        let ctl = ctl.clone();
        worker_handles.push(
            std::thread::Builder::new()
                .name(format!("worker{i}"))
                .spawn(move || {
                    pipeline::worker_loop(
                        rx, layout, ready, pool, renderer_kind, color_mode, stop, stats, ctl,
                    )
                })
                .expect("worker thread spawn"),
        );
    }
    drop(rx);

    // Watcher: meldet, wenn alle Worker fertig sind (= Decoder-EOF verarbeitet)
    let decoder_done = Arc::new(AtomicBool::new(false));
    {
        let done = decoder_done.clone();
        std::thread::spawn(move || {
            for h in worker_handles {
                let _ = h.join();
            }
            done.store(true, Ordering::SeqCst);
        });
    }

    let clock = Arc::new(clock::Clock::new());

    if tty {
        let stop = stop.clone();
        let clock = clock.clone();
        let ctl = ctl.clone();
        let duration = info.duration;
        std::thread::Builder::new()
            .name("input".into())
            .spawn(move || pipeline::input_thread(stop, clock, ctl, duration))
            .expect("input thread spawn");
    }

    // --- Wiedergabe ---
    let t_start = Instant::now();
    pipeline::run_output(
        ready,
        pool,
        layout,
        clock,
        fps,
        args.renderer,
        stats,
        stop.clone(),
        ctl.clone(),
        args,
        term,
        tty,
        decoder_done,
        info.aspect(),
    );
    eprintln!("show: Wiedergabe beendet nach {:.2} s (Realzeit)", t_start.elapsed().as_secs_f64());

    // Decoder sauber beenden
    stop.store(true, Ordering::SeqCst);
    terminal::STOP.store(true, Ordering::SeqCst);
    let _ = dec_handle.join();

    0
}
