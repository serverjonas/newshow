//! Master Clock (Auftrag §6): monotone Echtzeituhr.
//!
//! Grundsatz: Die Uhr kontrolliert den Renderer, nie umgekehrt.
//! `pos()` liefert die aktuelle Videoposition in Sekunden; der Output-Loop
//! leitet daraus ab, welcher Frame angezeigt werden soll.
//!
//! Die Uhr kennt drei Eingriffe:
//! - `pause()` / `resume()`: friert die Position ein und läuft danach weiter.
//! - `set_speed()`: ändert die Abspielgeschwindigkeit; die Position springt
//!   dabei nicht, weil sie beim Umschalten neu verankert wird.
//! - `seek_to()`: setzt die Position hart auf einen neuen Wert.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Kleinste erlaubte Geschwindigkeit (halbe Geschwindigkeit).
pub const SPEED_MIN: f64 = 0.5;
/// Größte erlaubte Geschwindigkeit (Schutz vor versehentlichem Endlos-Hochschalten).
pub const SPEED_MAX: f64 = 16.0;
/// Schrittweite beim Erhöhen/Senken um eine Stufe.
pub const SPEED_STEP: f64 = 1.0;

pub struct Clock {
    /// Position beim Pausieren bzw. beim letzten Neuverankern (ns, fixed-point).
    fixed_ns: AtomicU64,
    paused: AtomicBool,
    /// Geschwindigkeit als f64-Bits (1.0 = Normalgeschwindigkeit).
    speed_bits: AtomicU64,
    /// Moment der letzten Fortsetzung / Neuverankerung.
    resume: Mutex<Instant>,
}

impl Clock {
    pub fn new() -> Clock {
        Clock {
            fixed_ns: AtomicU64::new(0),
            paused: AtomicBool::new(false),
            speed_bits: AtomicU64::new(1.0f64.to_bits()),
            resume: Mutex::new(Instant::now()),
        }
    }

    /// Aktuelle Videoposition in Sekunden.
    pub fn pos(&self) -> f64 {
        let fixed = self.fixed_ns.load(Ordering::SeqCst) as f64 / 1e9;
        if self.paused.load(Ordering::SeqCst) {
            fixed
        } else {
            fixed + self.resume.lock().unwrap().elapsed().as_secs_f64() * self.speed()
        }
    }

    pub fn paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    /// Aktuelle Geschwindigkeit (1.0 = normal).
    pub fn speed(&self) -> f64 {
        f64::from_bits(self.speed_bits.load(Ordering::SeqCst))
    }

    /// Verankert die Uhr neu: Position = aktueller Stand, `resume` = jetzt.
    /// Aufrufer hält die `resume`-Sperre.
    fn reanchor_locked(&self, guard: &mut Instant) {
        let fixed = self.fixed_ns.load(Ordering::SeqCst) as f64 / 1e9;
        let p = fixed + guard.elapsed().as_secs_f64() * self.speed();
        self.fixed_ns.store((p.max(0.0) * 1e9) as u64, Ordering::SeqCst);
        *guard = Instant::now();
    }

    pub fn pause(&self) {
        let mut g = self.resume.lock().unwrap();
        if self.paused.load(Ordering::SeqCst) {
            return;
        }
        // Wichtig: erst die laufende Position einfrieren, dann das Flag setzen.
        // Umgekehrt liefert `pos()` schon den alten Stand und die Wiedergabe
        // springt beim Fortsetzen zurück.
        self.reanchor_locked(&mut g);
        self.paused.store(true, Ordering::SeqCst);
    }

    pub fn resume(&self) {
        let mut g = self.resume.lock().unwrap();
        if self.paused.swap(false, Ordering::SeqCst) {
            *g = Instant::now();
        }
    }

    pub fn toggle(&self) {
        if self.paused() {
            self.resume();
        } else {
            self.pause();
        }
    }

    /// Setzt die Geschwindigkeit ohne Positionssprung.
    pub fn set_speed(&self, speed: f64) {
        let speed = speed.clamp(SPEED_MIN, SPEED_MAX);
        let mut g = self.resume.lock().unwrap();
        if !self.paused.load(Ordering::SeqCst) {
            self.reanchor_locked(&mut g);
        }
        self.speed_bits.store(speed.to_bits(), Ordering::SeqCst);
    }

    /// Eine Stufe schneller: 1 → 2 → 3 … (0.5 → 1).
    pub fn speed_up(&self) -> f64 {
        let s = self.speed();
        let n = if s < 1.0 { 1.0 } else { s + SPEED_STEP };
        self.set_speed(n);
        self.speed()
    }

    /// Eine Stufe langsamer: 3 → 2 → 1 → 0.5 (dann bleibt es bei 0.5).
    pub fn speed_down(&self) -> f64 {
        let s = self.speed();
        let n = if s <= 1.0 { SPEED_MIN } else { s - SPEED_STEP };
        self.set_speed(n);
        self.speed()
    }

    /// Springt hart auf `t` Sekunden (Fortsetzen läuft von dort weiter).
    pub fn seek_to(&self, t: f64) {
        let mut g = self.resume.lock().unwrap();
        self.fixed_ns
            .store((t.max(0.0) * 1e9) as u64, Ordering::SeqCst);
        *g = Instant::now();
    }

    /// Wandelt eine Frame-Index-Deadline in einen `Instant` auf der Zeitskala
    /// der Uhr um (Pause, Seek und Geschwindigkeit eingerechnet).
    pub fn deadline_for(&self, index: u64, fps: f64) -> Instant {
        let resume = *self.resume.lock().unwrap();
        let fixed = self.fixed_ns.load(Ordering::SeqCst) as f64 / 1e9;
        let speed = self.speed().max(1e-3);
        let t = ((index as f64 / fps - fixed) / speed).max(0.0);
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

    /// Regression: Pause hat die Position auf den alten Stand (0) zurückgesetzt,
    /// wodurch das Fortsetzen bei Sekunde 0 hing.
    #[test]
    fn pause_keeps_current_position() {
        let c = Clock::new();
        std::thread::sleep(Duration::from_millis(60));
        c.pause();
        let p = c.pos();
        std::thread::sleep(Duration::from_millis(40));
        c.resume();
        let q = c.pos();
        assert!(p >= 0.05, "Pause muss die Laufposition einfrieren: {p}");
        assert!(q >= p - 0.01, "Fortsetzen darf nicht zurückspringen: {p} → {q}");
    }

    #[test]
    fn speed_steps_follow_spec() {
        let c = Clock::new();
        assert_eq!(c.speed(), 1.0);
        assert_eq!(c.speed_up(), 2.0);
        assert_eq!(c.speed_up(), 3.0);
        assert_eq!(c.speed_down(), 2.0);
        assert_eq!(c.speed_down(), 1.0);
        // Bei 1 geht es auf 0.5 …
        assert_eq!(c.speed_down(), 0.5);
        assert_eq!(c.speed_down(), 0.5, "0.5 ist die Untergrenze");
        // … und von dort wieder auf 1 (nicht 1.5).
        assert_eq!(c.speed_up(), 1.0);
        assert_eq!(c.speed_up(), 2.0);
    }

    #[test]
    fn speed_does_not_jump_position() {
        let c = Clock::new();
        std::thread::sleep(Duration::from_millis(60));
        c.set_speed(4.0);
        let p = c.pos();
        assert!(p >= 0.05 && p < 0.12, "Position darf beim Umschalten nicht springen: {p}");
        std::thread::sleep(Duration::from_millis(60));
        let q = c.pos();
        assert!(q - p > 0.18, "bei 4× muss die Position schneller laufen: {p} → {q}");
    }

    #[test]
    fn seek_to_sets_position_and_continues() {
        let c = Clock::new();
        c.seek_to(123.0);
        let p = c.pos();
        assert!((p - 123.0).abs() < 0.05, "pos nach Seek = {p}");
        std::thread::sleep(Duration::from_millis(40));
        assert!(c.pos() > 123.0, "nach dem Seek muss die Uhr weiterlaufen");
        c.pause();
        c.seek_to(5.0);
        assert!((c.pos() - 5.0).abs() < 0.01, "Seek im Pausenzustand hält die Position");
    }

    #[test]
    fn deadline_matches_pos() {
        let c = Clock::new();
        let d = c.deadline_for(30, 30.0); // 1 s
        let wait = d.saturating_duration_since(Instant::now());
        assert!(wait.as_secs_f64() > 0.9 && wait.as_secs_f64() < 1.1, "wait = {wait:?}");
    }

    #[test]
    fn deadline_scales_with_speed() {
        let c = Clock::new();
        c.set_speed(2.0);
        let d = c.deadline_for(30, 30.0); // 1 s Video bei 2× = 0.5 s Echtzeit
        let wait = d.saturating_duration_since(Instant::now());
        assert!(wait.as_secs_f64() > 0.4 && wait.as_secs_f64() < 0.6, "wait = {wait:?}");
    }
}
