//! Master Clock (Auftrag §6): monotone Echtzeituhr.
//!
//! Grundsatz: Die Uhr kontrolliert den Renderer, nie umgekehrt.
//! `pos()` liefert die aktuelle Videoposition in Sekunden; der Output-Loop
//! leitet daraus ab, welcher Frame angezeigt werden soll.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub struct Clock {
    /// Position beim Pausieren (ns, fixed-point).
    fixed_ns: AtomicU64,
    paused: AtomicBool,
    /// Moment der letzten Fortsetzung.
    resume: Mutex<Instant>,
}

impl Clock {
    pub fn new() -> Clock {
        Clock {
            fixed_ns: AtomicU64::new(0),
            paused: AtomicBool::new(false),
            resume: Mutex::new(Instant::now()),
        }
    }

    /// Aktuelle Videoposition in Sekunden.
    pub fn pos(&self) -> f64 {
        let fixed = self.fixed_ns.load(Ordering::SeqCst) as f64 / 1e9;
        if self.paused.load(Ordering::SeqCst) {
            fixed
        } else {
            fixed + self.resume.lock().unwrap().elapsed().as_secs_f64()
        }
    }

    pub fn pause(&self) {
        if !self.paused.swap(true, Ordering::SeqCst) {
            self.fixed_ns
                .store((self.pos() * 1e9) as u64, Ordering::SeqCst);
        }
    }

    pub fn resume(&self) {
        if self.paused.swap(false, Ordering::SeqCst) {
            *self.resume.lock().unwrap() = Instant::now();
        }
    }

    pub fn toggle(&self) {
        if self.paused.load(Ordering::SeqCst) {
            self.resume();
        } else {
            self.pause();
        }
    }

    /// Wandelt eine Frame-Index-Deadline in einen `Instant` auf der Zeitskala
    /// der Uhr um (pausenbedingte Verschiebungen eingerechnet).
    pub fn deadline_for(&self, index: u64, fps: f64) -> Instant {
        let resume = *self.resume.lock().unwrap();
        let fixed = self.fixed_ns.load(Ordering::SeqCst) as f64 / 1e9;
        let t = (index as f64 / fps - fixed).max(0.0);
        resume + Duration::from_secs_f64(t)
    }
}

impl Default for Clock {
    fn default() -> Self {
        Clock::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_advances_in_realtime() {
        let c = Clock::new();
        std::thread::sleep(Duration::from_millis(50));
        let p = c.pos();
        assert!(p >= 0.045 && p <= 0.2, "pos = {p}");
    }

    #[test]
    fn clock_pause_freezes_position() {
        let c = Clock::new();
        std::thread::sleep(Duration::from_millis(30));
        c.pause();
        let p1 = c.pos();
        std::thread::sleep(Duration::from_millis(60));
        let p2 = c.pos();
        assert!((p1 - p2).abs() < 0.01, "Uhr darf pausiert nicht laufen: {p1} vs {p2}");
        c.resume();
        std::thread::sleep(Duration::from_millis(30));
        let p3 = c.pos();
        assert!(p3 > p2 + 0.02, "Uhr muss nach Resume weiterlaufen: {p2} → {p3}");
    }

    #[test]
    fn deadline_matches_pos() {
        let c = Clock::new();
        let d = c.deadline_for(30, 30.0); // 1 s
        let wait = d.saturating_duration_since(Instant::now());
        assert!(wait.as_secs_f64() > 0.9 && wait.as_secs_f64() < 1.1, "wait = {wait:?}");
    }
}
