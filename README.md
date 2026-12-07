# show — hochperformanter Terminal-Videoplayer in Rust

Spielt Videos direkt im Terminal als **Textbild aus Unicode-Zeichen + ANSI-Farbcodes** ab.
Keine Terminal-Grafikprotokolle (kein Kitty/Sixel/iTerm2) — nur normale ANSI/Truecolor-Ausgabe
über `stdout`, funktioniert in jedem ANSI-kompatiblen Terminal (Kitty, Alacritty, GNOME Terminal,
Konsole, WezTerm, xterm, …).

```text
$ show video.mp4
```

- `q` beendet sofort (ohne Enter), `Leertaste` pausiert/startet, `Ctrl+C` beendet sauber.
- Pfeiltasten: `←`/`→` springen 10 s zurück/vor, `↑`/`↓` ändern die Geschwindigkeit
  (1× → 2× → 3× …; unter 1× geht es auf 0.5×, von dort wieder auf 1×).
- Die Wiedergabe bleibt **immer echtzeitkorrekt**: Die Master Clock bestimmt die
  Videoposition; überholte Frames werden verworfen (Frame Dropping). Ein langsamer
  Renderer kann das Video niemals verlangsamen.
- Terminal-Resize wird automatisch erkannt; das Video wird neu skaliert, ohne Neustart.
- Half-Block-Rendering: zwei Bildpixel pro Terminalzelle (▀ mit fg/bg) für doppelte
  vertikale Auflösung.

## Steuerung

| Taste | Wirkung |
|---|---|
| `Leertaste` | Pause / Weiter (Position bleibt erhalten) |
| `←` / `→` | 10 s zurück / vor — echter Decoder-Sprung (Keyframe-genau, `avformat_seek_file`) |
| `↑` / `↓` | Geschwindigkeit eine Stufe höher / niedriger |
| `q`, `Ctrl+C` | beenden |

Geschwindigkeitsstufen: `0.5× · 1× · 2× · 3× · 4× …` (max. 16×). Von 1× geht es
abwärts auf 0.5× und von dort wieder auf 1× (nicht auf 1.5×). Die Uhr wird beim
Umschalten neu verankert, die Position springt also nicht.

Sprünge führt der Decoder-Thread aus (nur er besitzt den `AVFormatContext`). Jeder
Sprung erhöht eine *Frame-Generation*: was vorher dekodiert oder gerendert wurde,
ist damit veraltet und wird in der Pipeline verworfen, statt kurz falsche Bilder
anzuzeigen.

## Architektur

```text
VIDEO → Decoder (FFmpeg, Thread)
         ↓
      Frame Queue (begrenzt, konfigurierbar)
         ↓
      Worker × N (skalieren + ANSI-Rendern, parallel)
         ↓
      Ready Queue (begrenzt, geordnet nach Frame-ID)
         ↓
      Master Clock (entscheidet, welcher Frame angezeigt wird)
         ↓
      ANSI-Ausgabe (ein großer write() pro Frame, Buffer-Pool)
         ↓
      stdout → Terminal
```

- **Decoder** (`src/decoder.rs`): `ffmpeg-next`, dekodiert in einem eigenen Thread so
  schnell wie möglich in eine begrenzte Queue (kein unbegrenztes RAM-Wachstum).
- **Worker** (`src/pipeline.rs`): skalieren mit FFmpeg `swscale` und rendern parallel;
  die Ergebnisse werden über eine `BTreeMap<frame_index, …>` in Reihenfolge gebracht.
  Die Ready-Queue ist begrenzt (`--queue` Frames + ein Frame pro Worker); ist sie voll,
  blockieren die Worker und bremsen über die Frame-Queue den Decoder — sonst würde der
  Player dem Abspieltempo beliebig weit vorausrendern und den ganzen RAM füllen.
- **Master Clock** (`src/clock.rs`): monotone Echtzeituhr; der Renderer kontrolliert die
  Uhr nie. Bei Überlast werden alte Frames verworfen statt das Video zu verlangsamen.
- **Renderer** (`src/render.rs`): HalfBlock (▀, 2 Pixel/Zelle) und Pixel (1 Pixel/Zelle).
  ANSI-Sequenzen werden minimiert (Farbe nur bei Änderung, Run-Length-Kollaps,
  Leerzeichen statt ▀ bei fg==bg) und direkt in wiederverwendete `Vec<u8>`-Buffer
  geschrieben (keine String-Allokationen, keine `format!`).
- **Terminal** (`src/terminal.rs`): Rohmodus, Cursor verstecken, Alt-Screen; der Zustand
  wird bei `q`, Ctrl+C, Fehlern und Panics zuverlässig wiederhergestellt (RAII + `catch_unwind`).

## Bauen

Voraussetzungen: Rust-Toolchain, **FFmpeg ≥ 9.0 mit Entwicklungs-Headern**,
`pkg-config` sowie `clang`/libclang (bindgen erzeugt daraus die FFI-Bindings).
FFmpeg wird **nicht** mitkompiliert, sondern dynamisch gelinkt:

```bash
# Falls RUSTC_WRAPPER gesetzt ist (z. B. sccache), für den Build entfernen:
env -u RUSTC_WRAPPER cargo build --release   # ~30 s
./target/release/show video.mp4
```

Das Binary ist dadurch ~0,7 MB groß (statt ~26 MB mit statisch gebündeltem FFmpeg)
und nutzt die Codec-/Hardware-Unterstützung des System-FFmpeg mit.

Für Arch gibt es ein `PKGBUILD` (`depends=('ffmpeg')`, `makedepends=('rust' 'clang' 'pkg-config')`).

## CLI

```text
show <video> [breite] [optionen]

  --fps N          Ziel-Framerate der Master Clock (Default: aus Video)
  --width N        Ausgabebreite in Zeichen erzwingen
  --height N       Terminal-Höhe erzwingen (Benchmark/ohne TTY)
  --renderer NAME  halfblock (Default) | pixel
  --color MODE     truecolor (Default) | 256
  --workers N      Anzahl Render-Worker (Default: CPU-Kerne, max 8)
  --queue N        Frame-Queue-Größe (Default: 6)
  --aspect F       Zeichen-Seitenverhältnis-Faktor (Default: 1.0)
  --adaptive       Auflösung automatisch senken, falls Frames gedroppt werden
  --unthrottled    ohne Master Clock rendern (max. Durchsatz)
  --frames N       nach N angezeigten Frames beenden
  --benchmark      Statistik alle 2 s + Endbericht auf stderr
  --help | --version
```

## Benchmarken

```bash
./bench.sh                 # Standard-Suite (4 Videos × 5 Terminalgrößen)
./bench.sh --unthrottled    # Render-Durchsatz ohne Master Clock
```

Gemessen werden u. a. (siehe `src/stats.rs`): decode/render/write-Zeit pro Frame,
Queue-Wartezeit, gedroppte vs. angezeigte Frames, effektive FPS, ANSI-Bytes pro Frame
und pro Sekunde, CPU-Auslastung und RSS. Damit lässt sich gezielt der Flaschenhals
finden (Auftrag §30/§31).

### Gemessene Ergebnisse (Ubuntu 24.04, 2 Kerne, 8-s-Testvideos)

| Video | Terminal | eff. FPS | dropped | Bytes/Frame | decode | render | write |
|---|---|---|---|---|---|---|---|
| 640×360@24 | 120×40 | 24.00 | 0 | 44 KB | 0.71 ms | 0.12 ms | 0.006 ms |
| 1280×720@30 | 120×40 | 29.99 | 0 | 40 KB | 2.6 ms | 0.12 ms | 0.006 ms |
| 1280×720@30 | 320×100 | 29.99 | 0 | 175 KB | 2.5 ms | 0.51 ms | 0.007 ms |
| 1920×1080@30 | 240×80 | 29.99 | 0 | 102 KB | 5.3 ms | 0.29 ms | 0.005 ms |
| 1920×1080@60 | 120×40 | 60.00 | 0 | 38 KB | 5.1 ms | 0.13 ms | 0.005 ms |
| 1920×1080@60 | 320×100 | 60.00 | 0 | 166 KB | 5.4 ms | 0.68 ms | 0.005 ms |

**Befund:** Die Master Clock hält die Ziel-FPS in allen Fällen exakt (0 Drops). Der
Engpass ist der **Decoder** (5–6 ms/Frame bei 1080p); Renderer (≤ 0.7 ms) und
Terminal-I/O (≈ 0.006 ms, dank Buffer-Reuse und minimierten ANSI-Sequenzen) sind
vernachlässigbar. Maximaldurchsatz ohne Uhr (`--unthrottled`): ~174 FPS bei 1080p60.

**Grenze:** Kann der *Decoder* nicht mit Echtzeit mithalten (z. B. 4K60 auf 2 Kernen:
~19 ms/Frame > 16.6 ms Budget), verlangsamt sich die Wiedergabe physikalisch
unvermeidbar — die Uhr bleibt korrekt, es fehlen schlicht dekodierte Frames. Der
Endbericht weist das ehrlich aus (effektive FPS < Ziel-FPS). Für solche Fälle wäre
Hardware-Dekodierung oder gezieltes Frame-Skipping im Decoder nötig.

## Abhängigkeiten

- `ffmpeg-next` 9.1 (System-FFmpeg ≥ 9.0, dynamisch über pkg-config)
- `crossbeam-channel` (begrenzte Queues)
- `libc` (Terminal-I/O, Signale)

## Grenzen / Ausblick

- Audio ist (bewusst) nicht Teil von Version 1; die Architektur lässt sich später um
  eine Audio-Wiedergabe als alternative Master Clock erweitern.
- Frame-Timestamps werden aus `index / fps` abgeleitet (CFR-Annahme); für VFR-Quellen
  wäre eine PTS-basierte Variante nötig.
