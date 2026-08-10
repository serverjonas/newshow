//! Renderer: wandeln RGB24-Pixel in ANSI-Textbilder um.
//!
//! Strategie (Auftrag §13/§14):
//! - HalfBlock: zwei vertikale Pixel pro Terminalzelle via ▀ (fg=oberer, bg=unterer Pixel).
//!   Wenn oberer == unterer Pixel → nur bg + Leerzeichen (spart Escapes).
//! - Pixel: ein Pixel pro Zelle via bg + Leerzeichen.
//! - ANSI-Sequenzen werden minimiert: Farbe nur setzen, wenn sie sich ändert;
//!   gleiche (fg,bg)-Paare werden als Zeichen-Runs ausgegeben.
//! - Es wird direkt in einen wiederverwendbaren Vec<u8> geschrieben (keine Strings).

use crate::ansi::{self, ColorMode, PackedRgb};

/// Rendert einen Frame in ein ANSI-Textbild (inkl. HOME + CLEAR_DOWN-Envelope).
///
/// `pixels`: RGB24-Daten (stride beachten!), `w` Breite, `stride` Bytes pro Zeile.
pub fn render_frame(
    kind: RendererKind,
    pixels: &[u8],
    w: u32,
    stride: usize,
    mode: ColorMode,
    out: &mut Vec<u8>,
) {
    out.extend_from_slice(ansi::HOME);
    match kind {
        RendererKind::HalfBlock => render_halfblock(pixels, w, stride, mode, out),
        RendererKind::Pixel => render_pixel(pixels, w, stride, mode, out),
    }
    out.extend_from_slice(ansi::RESET);
    out.extend_from_slice(ansi::CLEAR_DOWN);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RendererKind {
    HalfBlock,
    Pixel,
}

/// Half-Block-Renderer: jede Terminalzelle zeigt 2 vertikale Bildpixel.
fn render_halfblock(pixels: &[u8], w: u32, stride: usize, mode: ColorMode, out: &mut Vec<u8>) {
    let wu = w as usize;
    let bytes_per_row = wu * 3;

    let mut prev_fg: Option<PackedRgb> = None;
    let mut prev_bg: Option<PackedRgb> = None;

    let mut y = 0usize;
    loop {
        let top_off = y * 2 * stride;
        let bot_off = top_off + stride;
        if bot_off + bytes_per_row > pixels.len() {
            break;
        }
        let top = &pixels[top_off..top_off + bytes_per_row];
        let bot = &pixels[bot_off..bot_off + bytes_per_row];

        let mut x = 0usize;
        while x < wu {
            let ti = x * 3;
            let t = ansi::pack(top[ti], top[ti + 1], top[ti + 2]);
            let b = ansi::pack(bot[ti], bot[ti + 1], bot[ti + 2]);

            // Run-Länge gleicher (t,b)-Paare
            let mut run = 1usize;
            while x + run < wu {
                let j = (x + run) * 3;
                if ansi::pack(top[j], top[j + 1], top[j + 2]) == t
                    && ansi::pack(bot[j], bot[j + 1], bot[j + 2]) == b
                {
                    run += 1;
                } else {
                    break;
                }
            }

            if t == b {
                if prev_bg != Some(t) {
                    ansi::push_bg(out, mode, t);
                    prev_bg = Some(t);
                }
                let start = out.len();
                out.resize(start + run, b' ');
            } else {
                if prev_fg != Some(t) {
                    ansi::push_fg(out, mode, t);
                    prev_fg = Some(t);
                }
                if prev_bg != Some(b) {
                    ansi::push_bg(out, mode, b);
                    prev_bg = Some(b);
                }
                let start = out.len();
                out.resize(start + run * 3, 0);
                let mut p = start;
                for _ in 0..run {
                    out[p..p + 3].copy_from_slice(&ansi::UPPER_HALF);
                    p += 3;
                }
            }

            x += run;
        }

        // Cursor in die nächste Zeile (kein Reset zwischen Zeilen — spart Bytes)
        let next_top = (y + 1) * 2 * stride;
        if next_top + bytes_per_row <= pixels.len() {
            out.extend_from_slice(ansi::CRLF);
        }
        y += 1;
    }
}

/// Pixel-Renderer: eine Terminalzelle pro Bildpixel (bg + Leerzeichen).
fn render_pixel(pixels: &[u8], w: u32, stride: usize, mode: ColorMode, out: &mut Vec<u8>) {
    let wu = w as usize;
    let bytes_per_row = wu * 3;
    let mut prev_bg: Option<PackedRgb> = None;

    let mut y = 0usize;
    loop {
        let row = y * stride;
        if row + bytes_per_row > pixels.len() {
            break;
        }
        let line = &pixels[row..row + bytes_per_row];

        let mut x = 0usize;
        while x < wu {
            let i = x * 3;
            let c = ansi::pack(line[i], line[i + 1], line[i + 2]);
            let mut run = 1usize;
            while x + run < wu {
                let j = (x + run) * 3;
                if ansi::pack(line[j], line[j + 1], line[j + 2]) == c {
                    run += 1;
                } else {
                    break;
                }
            }
            if prev_bg != Some(c) {
                ansi::push_bg(out, mode, c);
                prev_bg = Some(c);
            }
            let start = out.len();
            out.resize(start + run, b' ');
            x += run;
        }

        if (y + 1) * stride + bytes_per_row <= pixels.len() {
            out.extend_from_slice(ansi::CRLF);
        }
        y += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hilfsfunktion: RGB24-Bild mit konstanten Zeilen füllen.
    fn make_image(w: usize, h: usize, top_color: (u8, u8, u8), bot_color: (u8, u8, u8)) -> Vec<u8> {
        let stride = w * 3;
        let mut img = vec![0u8; stride * h];
        for y in 0..h {
            let c = if y % 2 == 0 { top_color } else { bot_color };
            for x in 0..w {
                let i = y * stride + x * 3;
                img[i] = c.0;
                img[i + 1] = c.1;
                img[i + 2] = c.2;
            }
        }
        img
    }

    #[test]
    fn halfblock_uniform_pair_uses_space() {
        // oberer Pixel == unterer Pixel → bg + Leerzeichen, kein ▀
        let img = make_image(4, 2, (255, 0, 0), (255, 0, 0));
        let mut out = Vec::new();
        render_frame(RendererKind::HalfBlock, &img, 4, 12, ColorMode::Truecolor, &mut out);
        let s = String::from_utf8(out.clone()).unwrap();
        assert!(s.starts_with("\x1b[H"));
        assert!(s.contains("\x1b[48;2;255;0;0m"));
        // 4 Leerzeichen für die 4 Zellen
        assert!(s.contains("\x1b[48;2;255;0;0m    "));
        assert!(!s.contains("▀"));
        assert!(s.ends_with("\x1b[0m\x1b[J"));
    }

    #[test]
    fn halfblock_different_colors_use_upper_half() {
        // oberer Pixel rot, unterer blau → fg=rot, bg=blau, Zeichen ▀
        let img = make_image(2, 2, (255, 0, 0), (0, 0, 255));
        let mut out = Vec::new();
        render_frame(RendererKind::HalfBlock, &img, 2, 6, ColorMode::Truecolor, &mut out);
        let s = String::from_utf8(out.clone()).unwrap();
        assert!(s.contains("\x1b[38;2;255;0;0m"));
        assert!(s.contains("\x1b[48;2;0;0;255m"));
        assert!(s.contains('▀'));
    }

    #[test]
    fn halfblock_run_length_collapses_escapes() {
        // 8 Spalten gleicher Farbe → nur EINE bg-Escape-Sequenz
        let img = make_image(8, 2, (10, 20, 30), (10, 20, 30));
        let mut out = Vec::new();
        render_frame(RendererKind::HalfBlock, &img, 8, 24, ColorMode::Truecolor, &mut out);
        let s = String::from_utf8(out.clone()).unwrap();
        let count = s.matches("\x1b[48;2;10;20;30m").count();
        assert_eq!(count, 1, "Farbe soll nur einmal gesetzt werden: {s}");
    }

    #[test]
    fn pixel_renderer_one_escape_per_run() {
        let img = make_image(6, 3, (1, 2, 3), (1, 2, 3));
        let mut out = Vec::new();
        render_frame(RendererKind::Pixel, &img, 6, 18, ColorMode::Truecolor, &mut out);
        let s = String::from_utf8(out.clone()).unwrap();
        // Konstantes Bild → NUR EINE bg-Escape-Sequenz (Run-Kollaps über Zeilen)
        assert_eq!(s.matches("\x1b[48;2;1;2;3m").count(), 1);
        // 3 Zeilen × 6 Spalten Leerzeichen
        assert!(s.contains("\r\n"));
        assert_eq!(s.matches(' ').count(), 18);
    }

    #[test]
    fn color256_maps_sane() {
        // Reines Schwarz → Farbwürfel-Ecke 16 (exakt #000000)
        assert_eq!(crate::ansi::rgb_to_xterm(0x000000), 16);
        // Reines Weiß → Farbwürfel-Ecke 231 (exakt #ffffff)
        assert_eq!(crate::ansi::rgb_to_xterm(0xffffff), 231);
        // Klassisches Rot → Würfelfarbe 196
        assert_eq!(crate::ansi::rgb_to_xterm(0xff0000), 196);
    }
}
