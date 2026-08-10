//! ANSI-Encoding: minimierte Escape-Sequenzen mit schneller Integer-Kodierung.
//!
//! Es wird pro Frame nur dann eine Farbe gesetzt, wenn sie sich ändert.
//! Alle Zahlen werden ohne Heap-Allokation direkt in den Buffer geschrieben.

/// 24-Bit RGB als u32 gepackt (0xRRGGBB).
pub type PackedRgb = u32;

#[inline]
pub fn pack(r: u8, g: u8, b: u8) -> PackedRgb {
    ((r as u32) << 16) | ((g as u32) << 8) | b as u32
}

#[inline]
fn unpack_r(c: PackedRgb) -> u8 {
    ((c >> 16) & 0xff) as u8
}
#[inline]
fn unpack_g(c: PackedRgb) -> u8 {
    ((c >> 8) & 0xff) as u8
}
#[inline]
fn unpack_b(c: PackedRgb) -> u8 {
    (c & 0xff) as u8
}

/// Schreibt eine Zahl 0..=255 als Ziffern in den Buffer (ohne Allokation).
#[inline]
fn push_byte(buf: &mut Vec<u8>, n: u8) {
    buf.push(n);
}

#[inline]
fn push_num(buf: &mut Vec<u8>, n: u8) {
    if n >= 100 {
        push_byte(buf, b'0' + n / 100);
        push_byte(buf, b'0' + (n / 10) % 10);
        push_byte(buf, b'0' + n % 10);
    } else if n >= 10 {
        push_byte(buf, b'0' + n / 10);
        push_byte(buf, b'0' + n % 10);
    } else {
        push_byte(buf, b'0' + n);
    }
}

/// Vordergrundfarbe setzen.
#[inline]
pub fn push_fg(buf: &mut Vec<u8>, mode: ColorMode, c: PackedRgb) {
    match mode {
        ColorMode::Truecolor => {
            buf.extend_from_slice(b"\x1b[38;2;");
            push_num(buf, unpack_r(c));
            buf.push(b';');
            push_num(buf, unpack_g(c));
            buf.push(b';');
            push_num(buf, unpack_b(c));
            buf.push(b'm');
        }
        ColorMode::Palette256 => {
            buf.extend_from_slice(b"\x1b[38;5;");
            push_num(buf, rgb_to_xterm(c));
            buf.push(b'm');
        }
    }
}

/// Hintergrundfarbe setzen.
#[inline]
pub fn push_bg(buf: &mut Vec<u8>, mode: ColorMode, c: PackedRgb) {
    match mode {
        ColorMode::Truecolor => {
            buf.extend_from_slice(b"\x1b[48;2;");
            push_num(buf, unpack_r(c));
            buf.push(b';');
            push_num(buf, unpack_g(c));
            buf.push(b';');
            push_num(buf, unpack_b(c));
            buf.push(b'm');
        }
        ColorMode::Palette256 => {
            buf.extend_from_slice(b"\x1b[48;5;");
            push_num(buf, rgb_to_xterm(c));
            buf.push(b'm');
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorMode {
    Truecolor,
    Palette256,
}

/// RGB → xterm-256-Index (6×6×6-Farbwürfel + 24 Graustufen), rein ganzzahlig.
#[inline]
pub fn rgb_to_xterm(c: PackedRgb) -> u8 {
    let r = unpack_r(c) as i32;
    let g = unpack_g(c) as i32;
    let b = unpack_b(c) as i32;

    // Farbwürfel: Kanal 0..255 → 0..5
    let cr = ((r * 5 + 127) / 255).clamp(0, 5);
    let cg = ((g * 5 + 127) / 255).clamp(0, 5);
    let cb = ((b * 5 + 127) / 255).clamp(0, 5);

    let cr8 = cr * 51;
    let cg8 = cg * 51;
    let cb8 = cb * 51;

    let dr = r - cr8;
    let dg = g - cg8;
    let db = b - cb8;
    let cube_dist = dr * dr + dg * dg + db * db;

    // Graustufen: 0,8,18,...,238
    let lum = (r * 30 + g * 59 + b * 11) / 100; // Helligkeit ≈ 0..255
    let gv = ((lum + 5) / 10).clamp(0, 23);
    let g8 = 8 + gv * 10;
    let dr = r - g8;
    let dg = g - g8;
    let db = b - g8;
    let gray_dist = dr * dr + dg * dg + db * db;

    if cube_dist <= gray_dist {
        (16 + 36 * cr + 6 * cg + cb) as u8
    } else {
        (232 + gv) as u8
    }
}

// --- Konstanten ---

/// Oberer Halbblock ▀ (UTF-8: E2 96 80)
pub const UPPER_HALF: [u8; 3] = [0xe2, 0x96, 0x80];

pub const RESET: &[u8] = b"\x1b[0m";
pub const CRLF: &[u8] = b"\r\n";
/// Cursor nach Hause (Position 1,1)
pub const HOME: &[u8] = b"\x1b[H";
/// Bildschirm von Cursor bis Ende löschen
pub const CLEAR_DOWN: &[u8] = b"\x1b[J";
