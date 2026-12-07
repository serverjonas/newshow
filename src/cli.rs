//! Kommandozeilen-Parsing.
//!
//! Aufruf:
//! ```text
//! show video.mp4 [width] [optionen]
//! ```
//! Optionen: --fps, --width, --height, --renderer, --color, --workers,
//! --queue, --aspect, --adaptive, --unthrottled, --benchmark, --frames, --help, --version

use std::path::PathBuf;

use crate::ansi::ColorMode;
use crate::render::RendererKind;

impl RendererKind {
    pub fn name(&self) -> &'static str {
        match self {
            RendererKind::HalfBlock => "halfblock",
            RendererKind::Pixel => "pixel",
        }
    }
}

impl ColorMode {
    pub fn name(&self) -> &'static str {
        match self {
            ColorMode::Truecolor => "truecolor",
            ColorMode::Palette256 => "256",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Args {
    pub video: PathBuf,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
    pub renderer: RendererKind,
    pub color: ColorMode,
    pub workers: Option<usize>,
    pub queue: usize,
    pub aspect: f64,
    pub adaptive: bool,
    pub benchmark: bool,
    pub unthrottled: bool,
    pub max_frames: Option<u64>,
}

impl Default for Args {
    fn default() -> Self {
        Args {
            video: PathBuf::new(),
            width: None,
            height: None,
            fps: None,
            renderer: RendererKind::HalfBlock,
            color: ColorMode::Truecolor,
            workers: None,
            queue: 6,
            aspect: 1.0,
            adaptive: false,
            benchmark: false,
            unthrottled: false,
            max_frames: None,
        }
    }
}

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn print_help() {
    eprintln!(
        "\
show {VERSION} – hochperformanter Terminal-Videoplayer (reines ANSI/Unicode-Output)

Verwendung:
  show <video> [breite] [optionen]

Positional:
  <video>                Videodatei (mp4, mkv, webm, mov, avi, ...)
  [breite]               maximale Terminal-Breite in Zeichen (optional)

Optionen:
  --fps N                Ziel-Framerate der Master Clock (Default: aus Video)
  --width N              Ausgabebreite in Zeichen erzwingen
  --height N             Terminal-Höhe in Zeichen erzwingen (Benchmark/ohne TTY)
  --renderer NAME        halfblock (Default) | pixel
  --color MODE           truecolor (Default) | 256
  --workers N            Anzahl Render-Worker (Default: CPU-Kerne)
  --queue N              Größe der Frame-Queue (Default: 6)
  --aspect F             Faktor für die Zeichen-Seitenverhältnis-Korrektur (Default: 1.0)
  --adaptive             adaptive Qualität: Auflösung senken, falls Frames gedroppt werden
  --unthrottled          ohne Master Clock rendern (max. Durchsatz messen)
  --frames N             nach N angezeigten Frames beenden
  --benchmark            Statistik alle 2 s und am Ende auf stderr ausgeben
  --debug                Synonym für --benchmark
  --help, -h             diese Hilfe
  --version, -V          Version anzeigen

Steuerung während der Wiedergabe:
  Leertaste              Pause / Weiter
  Pfeil links/rechts     10 s zurück / vor
  Pfeil oben/unten       Geschwindigkeit +1 / -1 (1× → 2× → 3× …; unter 1×: 0.5×)
  q, Ctrl+C              beenden
"
    );
}

pub fn parse<I: IntoIterator<Item = String>>(args: I) -> Result<Args, String> {
    let mut a = Args::default();
    let mut positional: Vec<String> = Vec::new();
    let mut it = args.into_iter();
    let mut width_pos: Option<u32> = None;

    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                print_help();
                std::process::exit(0);
            }
            "--version" | "-V" => {
                println!("show {VERSION}");
                std::process::exit(0);
            }
            "--fps" => {
                a.fps = Some(parse_num(it.next().ok_or("--fps braucht einen Wert")?)?);
            }
            "--width" => {
                a.width = Some(parse_num(it.next().ok_or("--width braucht einen Wert")?)?);
            }
            "--height" => {
                a.height = Some(parse_num(it.next().ok_or("--height braucht einen Wert")?)?);
            }
            "--renderer" => {
                let v = it.next().ok_or("--renderer braucht einen Wert")?;
                a.renderer = match v.as_str() {
                    "halfblock" | "blocks" => RendererKind::HalfBlock,
                    "pixel" | "pixels" => RendererKind::Pixel,
                    other => return Err(format!("unbekannter Renderer: {other} (halfblock|pixel)")),
                };
            }
            "--color" => {
                let v = it.next().ok_or("--color braucht einen Wert")?;
                a.color = match v.as_str() {
                    "truecolor" | "24bit" | "true" => ColorMode::Truecolor,
                    "256" | "xterm256" => ColorMode::Palette256,
                    other => return Err(format!("unbekannter Farbmodus: {other} (truecolor|256)")),
                };
            }
            "--workers" => {
                a.workers = Some(parse_num::<usize>(it.next().ok_or("--workers braucht einen Wert")?)?);
            }
            "--queue" => {
                a.queue = parse_num::<usize>(it.next().ok_or("--queue braucht einen Wert")?)?;
            }
            "--aspect" => {
                a.aspect = it
                    .next()
                    .ok_or("--aspect braucht einen Wert")?
                    .parse::<f64>()
                    .map_err(|_| "ungültiger --aspect Wert")?;
            }
            "--adaptive" => a.adaptive = true,
            "--unthrottled" => a.unthrottled = true,
            "--benchmark" | "--debug" => a.benchmark = true,
            "--frames" => {
                a.max_frames = Some(parse_num(it.next().ok_or("--frames braucht einen Wert")?)?);
            }
            s if s.starts_with('-') && s.len() > 1 => {
                return Err(format!("unbekannte Option: {s} (siehe --help)"));
            }
            _ => positional.push(arg),
        }
    }

    a.video = PathBuf::from(positional.first().ok_or("keine Videodatei angegeben (siehe --help)")?);
    if positional.len() >= 2 {
        width_pos = Some(parse_num(positional[1].clone())?);
    }

    // Positionale Breite gewinnt gegenüber --width
    if let Some(w) = width_pos {
        a.width = Some(w);
    }
    if a.queue == 0 {
        return Err("--queue muss >= 1 sein".into());
    }
    if a.aspect <= 0.0 {
        return Err("--aspect muss > 0 sein".into());
    }
    if a.workers == Some(0) {
        return Err("--workers muss >= 1 sein".into());
    }

    Ok(a)
}

fn parse_num<T: std::str::FromStr>(s: String) -> Result<T, String> {
    s.parse::<T>().map_err(|_| format!("ungültige Zahl: {s}"))
}
