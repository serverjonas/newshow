//! Benchmark-/Debug-Statistik (Auftrag §22).
//!
//! Messbar: decoded/rendered/displayed/dropped Frames, Render-/Write-/Decode-Zeit,
//! Queue-Wartezeit, ANSI-Bytes, effektive FPS, CPU-Auslastung, RAM.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

#[derive(Default)]
pub struct Stats {
    pub decoded: AtomicU64,
    pub rendered: AtomicU64,
    pub displayed: AtomicU64,
    pub dropped: AtomicU64,
    pub out_bytes: AtomicU64,
    /// Summen in Nanosekunden
    pub render_ns: AtomicU64,
    pub write_ns: AtomicU64,
    pub decode_ns: AtomicU64,
    /// Wartezeit des Decoders auf freie Queue-Slots (in ns)
    pub queue_wait_ns: AtomicU64,
    pub queue_wait_count: AtomicU64,
}

impl Stats {
    pub fn new() -> Stats {
        Stats::default()
    }
}

impl Stats {
    #[inline]
    pub fn rendered(&self) -> u64 {
        self.rendered.load(Ordering::Relaxed)
    }
    #[inline]
    pub fn displayed(&self) -> u64 {
        self.displayed.load(Ordering::Relaxed)
    }
    #[inline]
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
    #[inline]
    pub fn decoded(&self) -> u64 {
        self.decoded.load(Ordering::Relaxed)
    }
    #[inline]
    pub fn out_bytes(&self) -> u64 {
        self.out_bytes.load(Ordering::Relaxed)
    }
}

/// CPU-Zeit (utime+stime) des Prozesses in Sekunden — aus /proc/self/stat.
pub fn cpu_seconds() -> f64 {
    let s = match std::fs::read_to_string("/proc/self/stat") {
        Ok(s) => s,
        Err(_) => return 0.0,
    };
    let idx = match s.rfind(')') {
        Some(i) => i,
        None => return 0.0,
    };
    let rest = &s[idx + 2..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // rest beginnt bei Feld 3 (state); utime=Feld 14 → Index 11, stime=Feld 15 → Index 12
    let utime: f64 = fields.get(11).and_then(|f| f.parse().ok()).unwrap_or(0.0);
    let stime: f64 = fields.get(12).and_then(|f| f.parse().ok()).unwrap_or(0.0);
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    if ticks <= 0.0 {
        return 0.0;
    }
    (utime + stime) / ticks
}

/// Resident Set Size in Bytes — aus /proc/self/statm.
pub fn rss_bytes() -> u64 {
    let s = match std::fs::read_to_string("/proc/self/statm") {
        Ok(s) => s,
        Err(_) => return 0,
    };
    let v: Vec<u64> = s
        .split_whitespace()
        .filter_map(|x| x.parse().ok())
        .collect();
    let pages = v.get(1).copied().unwrap_or(0);
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
    pages * page_size
}

/// Ein Format-Helfer für stderr-Ausgaben.
pub struct Reporter {
    pub started: Instant,
    pub last_report: Instant,
    pub last_displayed: u64,
    pub last_out_bytes: u64,
    pub last_cpu: f64,
}

impl Reporter {
    pub fn new() -> Reporter {
        let now = Instant::now();
        Reporter {
            started: now,
            last_report: now,
            last_displayed: 0,
            last_out_bytes: 0,
            last_cpu: cpu_seconds(),
        }
    }

    /// Periodischer Bericht (alle `interval` Sekunden). Gibt true zurück, wenn ein
    /// Bericht geschrieben wurde.
    pub fn periodic(
        &mut self,
        stats: &Stats,
        target_fps: f64,
        unthrottled: bool,
        pos: f64,
        speed: f64,
    ) -> bool {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_report).as_secs_f64();
        if elapsed < 2.0 {
            return false;
        }
        let d = stats.displayed();
        let ob = stats.out_bytes();
        let cpu = cpu_seconds();
        let cpu_pct = ((cpu - self.last_cpu) / elapsed * 100.0).max(0.0);

        let eff_fps = (d - self.last_displayed) as f64 / elapsed;
        let out_per_s = (ob - self.last_out_bytes) as f64 / elapsed;

        eprintln!(
            "[bench] t={:>6.1}s  pos={:>7.2}s @ {:>4.1}x  eff={:>6.2} fps  target={:>5.1} fps  decoded={:<7} rendered={:<7} displayed={:<7} dropped={:<7}  out={:>7.1} KB/s  cpu={:>5.1}%  rss={} MiB",
            now.duration_since(self.started).as_secs_f64(),
            pos,
            speed,
            eff_fps,
            target_fps,
            stats.decoded(),
            stats.rendered(),
            d,
            stats.dropped(),
            out_per_s / 1024.0,
            cpu_pct,
            rss_bytes() / (1024 * 1024),
        );

        if unthrottled {
            let render_ms = avg_ms(stats.render_ns.load(Ordering::Relaxed), stats.rendered());
            let write_ms = avg_ms(stats.write_ns.load(Ordering::Relaxed), d);
            eprintln!(
                "[bench]   render Ø {:>6.3} ms/F  write Ø {:>6.3} ms/F",
                render_ms, write_ms
            );
        }

        self.last_report = now;
        self.last_displayed = d;
        self.last_out_bytes = ob;
        self.last_cpu = cpu;
        true
    }

    /// Endbericht.
    pub fn final_report(&self, stats: &Stats, target_fps: f64) {
        let total = self.started.elapsed().as_secs_f64().max(1e-9);
        let d = stats.displayed();
        let ob = stats.out_bytes();
        let decoded = stats.decoded();

        eprintln!("--- show: Endbericht ---");
        eprintln!(
            "Zeit: {:.2} s   Ziel-FPS: {:.1}   effektiv: {:.2} FPS",
            total,
            target_fps,
            d as f64 / total
        );
        eprintln!(
            "Frames: decoded {}   rendered {}   displayed {}   dropped {}   droprate {:.1}%",
            decoded,
            stats.rendered(),
            d,
            stats.dropped(),
            if d + stats.dropped() > 0 {
                100.0 * stats.dropped() as f64 / (d + stats.dropped()) as f64
            } else {
                0.0
            }
        );
        eprintln!(
            "Output: {} Bytes gesamt, {:.1} KB/s, {:.0} Bytes/Frame",
            ob,
            ob as f64 / 1024.0 / total,
            if d > 0 { ob as f64 / d as f64 } else { 0.0 }
        );
        eprintln!(
            "Timing: decode Ø {:.3} ms/F   render Ø {:.3} ms/F   write Ø {:.3} ms/F   queue-wait Ø {:.3} ms",
            avg_ms(stats.decode_ns.load(Ordering::Relaxed), decoded.max(1)),
            avg_ms(stats.render_ns.load(Ordering::Relaxed), stats.rendered().max(1)),
            avg_ms(stats.write_ns.load(Ordering::Relaxed), d.max(1)),
            avg_ms(stats.queue_wait_ns.load(Ordering::Relaxed), stats.queue_wait_count.load(Ordering::Relaxed).max(1)),
        );
        let cpu = cpu_seconds();
        eprintln!(
            "Ressourcen: CPU gesamt {:.1}s (Ø {:.0}% von 1 Kern)   RSS {} MiB",
            cpu,
            cpu / total * 100.0,
            rss_bytes() / (1024 * 1024)
        );
        eprintln!("--- Ende ---");
    }
}

fn avg_ms(ns_total: u64, count: u64) -> f64 {
    if count == 0 {
        0.0
    } else {
        ns_total as f64 / count as f64 / 1e6
    }
}
