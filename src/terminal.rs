//! Terminal-Zugriff: Rohmodus, Größe, ANSI-Steuersequenzen, Signal-Handler.
//!
//! Wichtig: Alle Terminals wiederherstellen (Rohmodus, Cursor, Alt-Screen),
//! egal wie das Programm endet.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

/// Wird von Signal-Handlern und der Eingabe-Schleife gesetzt.
pub static STOP: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TermSize {
    pub cols: u32,
    pub rows: u32,
}

pub fn is_tty(fd: i32) -> bool {
    unsafe { libc::isatty(fd) == 1 }
}

/// Terminalgröße via ioctl(TIOCGWINSZ). None, wenn kein TTY.
pub fn size(fd: i32) -> Option<TermSize> {
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) == 0 && ws.ws_col > 0 && ws.ws_row > 0 {
            Some(TermSize {
                cols: ws.ws_col as u32,
                rows: ws.ws_row as u32,
            })
        } else {
            None
        }
    }
}

/// RAII-Guard für den Terminal-Rohmodus (stdin).
pub struct RawMode {
    fd: i32,
    orig: libc::termios,
    active: bool,
}

impl RawMode {
    /// Setzt stdin in einen nicht-kanonischen, nicht-echoenden Modus
    /// mit nicht-blockierenden Reads (VMIN=0, VTIME=0).
    pub fn enter(fd: i32) -> io::Result<RawMode> {
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut t) != 0 {
                return Err(io::Error::last_os_error());
            }
            let orig = t;

            // cfmakeraw-artig, aber kontrolliert:
            t.c_iflag &= !(libc::BRKINT | libc::ICRNL | libc::INPCK | libc::ISTRIP | libc::IXON);
            t.c_oflag &= !libc::OPOST;
            t.c_cflag |= libc::CS8;
            t.c_lflag &= !(libc::ECHO | libc::ICANON | libc::IEXTEN | libc::ISIG);
            t.c_cc[libc::VMIN] = 0;
            t.c_cc[libc::VTIME] = 0;

            if libc::tcsetattr(fd, libc::TCSANOW, &t) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(RawMode { fd, orig, active: true })
        }
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        if self.active {
            unsafe {
                libc::tcsetattr(self.fd, libc::TCSANOW, &self.orig);
            }
            self.active = false;
        }
    }
}

extern "C" fn on_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

/// Installiert Handler für SIGINT/SIGTERM/SIGHUP, die den STOP-Flag setzen.
pub fn install_signal_handlers() {
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGHUP, on_signal as *const () as libc::sighandler_t);
    }
}

// --- ANSI-Sequenzen ---

pub const ENTER_ALT: &[u8] = b"\x1b[?1049h";
pub const LEAVE_ALT: &[u8] = b"\x1b[?1049l";
pub const HIDE_CURSOR: &[u8] = b"\x1b[?25l";
pub const SHOW_CURSOR: &[u8] = b"\x1b[?25h";

/// Schreibt komplett nach stdout (fd 1) mit möglichst wenigen write()-Aufrufen.
pub fn write_stdout(buf: &[u8]) -> io::Result<usize> {
    let mut written = 0usize;
    while written < buf.len() {
        let n = unsafe { libc::write(1, buf[written..].as_ptr() as *const libc::c_void, buf.len() - written) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        written += n as usize;
    }
    Ok(written)
}
