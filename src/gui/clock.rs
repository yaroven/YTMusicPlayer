//! The song's clock in the window: the position from the last snapshot,
//! run on by the wall clock between snapshots (lyrics, the clip).
//!
//! A snapshot's position is up to ~150 ms old when it lands (the player
//! thread publishes it every 100 ms, then it crosses to the UI thread), so
//! taking it as is moved the clock back a little at every snapshot: a lyrics
//! line that had just lit fell back to the one before and lit again (the
//! user's "jumping lyrics", 2026-12-03). Small steps back are that lag, not
//! a seek, and are ignored while playing.

use std::time::{Duration, Instant};

/// A snapshot this far behind the running clock is lag, not a seek.
const LAG: Duration = Duration::from_millis(400);

#[derive(Debug, Clone, Copy)]
pub struct SongClock {
    /// Position at the last accepted snapshot.
    at: Duration,
    /// When it was taken (`None`: paused).
    since: Option<Instant>,
}

impl SongClock {
    pub fn new(position: Duration, playing: bool) -> Self {
        Self {
            at: position,
            since: playing.then(Instant::now),
        }
    }

    pub fn now(&self) -> Duration {
        self.since.map_or(self.at, |t| self.at + t.elapsed())
    }

    /// Takes a snapshot's position, except a step back smaller than [`LAG`]
    /// while playing on. Returns how far the clock moved.
    pub fn follow(&mut self, position: Duration, playing: bool) -> Duration {
        self.follow_at(position, playing, Instant::now())
    }

    fn follow_at(&mut self, position: Duration, playing: bool, now: Instant) -> Duration {
        let running = self.since.map_or(self.at, |t| self.at + (now - t));
        let lag = running.saturating_sub(position);
        if playing && self.since.is_some() && position < running && lag < LAG {
            return Duration::ZERO;
        }
        self.at = position;
        self.since = playing.then_some(now);
        running.abs_diff(position)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(v: u64) -> Duration {
        Duration::from_millis(v)
    }

    #[test]
    fn a_late_snapshot_does_not_move_the_clock_back() {
        let t0 = Instant::now();
        let mut clock = SongClock {
            at: ms(10_000),
            since: Some(t0),
        };
        // 1 s later the clock says 11.0 s; the snapshot, 120 ms old, 10.88.
        assert_eq!(clock.follow_at(ms(10_880), true, t0 + ms(1000)), ms(0));
        assert_eq!(clock.at, ms(10_000), "kept running");
        // Ahead of the clock: taken.
        clock.follow_at(ms(11_250), true, t0 + ms(1200));
        assert_eq!(clock.at, ms(11_250));
    }

    #[test]
    fn seeks_pauses_and_new_songs_are_taken() {
        let t0 = Instant::now();
        let mut clock = SongClock {
            at: ms(60_000),
            since: Some(t0),
        };
        // Seek back.
        assert_eq!(clock.follow_at(ms(30_000), true, t0), ms(30_000));
        assert_eq!(clock.at, ms(30_000));
        // Paused a little behind: the exact place counts.
        clock.follow_at(ms(29_900), false, t0);
        assert_eq!((clock.at, clock.since), (ms(29_900), None));
        // Playing again from a paused clock: taken as is.
        clock.follow_at(ms(29_850), true, t0);
        assert_eq!(clock.at, ms(29_850));
        // The next song starts at 0.
        clock.follow_at(ms(0), true, t0 + ms(5000));
        assert_eq!(clock.at, ms(0));
    }
}
