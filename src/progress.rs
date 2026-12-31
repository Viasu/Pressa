use std::{
    collections::VecDeque,
    fmt,
    time::{Duration, Instant},
};

pub struct Progress<'a> {
    pub index: usize,
    pub name: &'a str,
    pub bytes: u64,
    pub total: u64,
    pub bytes_per_second: f64,
    pub eta_seconds: f64,
}

impl fmt::Display for Progress<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let percent = if self.total == 0 {
            100.
        } else {
            100. * self.bytes as f64 / self.total as f64
        };
        write!(
            f,
            "{percent:.1}%  {:.1} MiB/s  ETA {:.0}s  {}",
            self.bytes_per_second / 1048576.,
            self.eta_seconds,
            self.name
        )
    }
}

pub(crate) struct Meter {
    samples: VecDeque<(Instant, u64)>,
}

impl Meter {
    pub fn new(start: Instant) -> Self {
        Self {
            samples: VecDeque::from([(start, 0)]),
        }
    }
    pub fn update<'a>(
        &mut self,
        now: Instant,
        index: usize,
        name: &'a str,
        bytes: u64,
        total: u64,
    ) -> Option<Progress<'a>> {
        let last = self.samples.back()?.0;
        if bytes != total && now.duration_since(last) < Duration::from_millis(100) {
            return None;
        }
        while self.samples.len() > 1
            && now.duration_since(self.samples[1].0) >= Duration::from_secs(2)
        {
            self.samples.pop_front();
        }
        let (start, base) = self.samples[0];
        let rate = (bytes - base) as f64 / now.duration_since(start).as_secs_f64().max(0.001);
        self.samples.push_back((now, bytes));
        Some(Progress {
            index,
            name,
            bytes,
            total,
            bytes_per_second: rate,
            eta_seconds: (total - bytes) as f64 / rate.max(1.),
        })
    }
}

#[test]
fn recent_speed_and_final_event() {
    let start = Instant::now();
    let mut meter = Meter::new(start);
    let mut tick = |ms, n| meter.update(start + Duration::from_millis(ms), 0, "x", n, 1500);
    assert!(tick(50, 100).is_none());
    assert_eq!(tick(1000, 1000).unwrap().bytes_per_second, 1000.);
    tick(2000, 1100);
    let slow = tick(3000, 1200).unwrap();
    assert_eq!(slow.bytes_per_second, 100.);
    assert_eq!(slow.eta_seconds, 3.);
    assert_eq!(tick(3010, 1500).unwrap().eta_seconds, 0.);
}
