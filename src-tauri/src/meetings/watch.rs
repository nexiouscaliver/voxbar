//! Notices a recording nobody means to keep: the call is over, or nothing
//! has been said for a long time, and VoxBar is still recording.

/// Peak level under which a track holds nothing at all: no app is playing.
const NOTHING: f32 = 1e-5;
/// Peak level speech easily passes.
const TALK: f32 = 0.03;
const MINUTE: u64 = 60_000;
/// Talk on the call before its end can be noticed.
const MIN_CALL: u64 = MINUTE / 2;
const CALL_OVER: u64 = 3 * MINUTE;
const QUIET: u64 = 10 * MINUTE;
const LONG: u64 = 60 * MINUTE;
/// Wait before the second reminder; doubles from there.
const AGAIN: u64 = 10 * MINUTE;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reminder {
    CallOver,
    Quiet,
    /// Another full hour.
    Long,
}

#[derive(Default)]
pub struct Watch {
    last: u64,
    talked: u64,
    /// When the call track last held anything, and either track speech.
    playing: u64,
    speech: u64,
    /// Reminders since then, and when the next is due.
    sent: u32,
    next: u64,
    hours: u64,
}

impl Watch {
    /// Feed the peak levels since the last call.
    pub fn tick(&mut self, now: u64, mic: f32, call: f32) -> Option<Reminder> {
        let passed = now.saturating_sub(self.last);
        self.last = now;
        if call > NOTHING {
            self.playing = now;
        }
        if call > TALK {
            self.talked += passed;
        }
        if call > TALK || mic > TALK {
            self.speech = now;
        }
        let over = self.talked >= MIN_CALL && now - self.playing >= CALL_OVER;
        let quiet = now - self.speech >= QUIET;
        if !over && !quiet {
            self.sent = 0;
            self.next = 0;
        } else if now >= self.next {
            self.next = now + (AGAIN << self.sent.min(4));
            self.sent += 1;
            return Some(if over {
                Reminder::CallOver
            } else {
                Reminder::Quiet
            });
        }
        let new_hour = now / LONG > self.hours;
        self.hours = now / LONG;
        // Already being reminded for a better reason.
        (new_hour && !over && !quiet).then_some(Reminder::Long)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minutes at which reminders come, for `(minutes, mic, call)` stretches.
    fn reminders(stretches: &[(u64, f32, f32)]) -> Vec<(u64, Reminder)> {
        let mut watch = Watch::default();
        let mut now = 0;
        let mut found = Vec::new();
        for &(minutes, mic, call) in stretches {
            for _ in 0..minutes * 60 {
                now += 1000;
                found.extend(watch.tick(now, mic, call).map(|r| (now / MINUTE, r)));
            }
        }
        found
    }

    #[test]
    fn a_forgotten_recording_is_noticed_and_reminded_ever_less() {
        // A 40 minute call, then typing with nothing playing.
        let found = reminders(&[(40, 0.3, 0.3), (50, 0.01, 0.0)]);
        assert_eq!(
            found,
            [
                (43, Reminder::CallOver),
                (53, Reminder::CallOver),
                (73, Reminder::CallOver)
            ]
        );
    }

    #[test]
    fn a_running_call_is_only_mentioned_by_the_hour() {
        // Line noise while the other side listens, then talk again.
        let found = reminders(&[(5, 0.3, 0.3), (8, 0.3, 0.0002), (60, 0.0, 0.3)]);
        assert_eq!(found, [(60, Reminder::Long)]);
    }

    #[test]
    fn silence_without_a_call_is_noticed_too() {
        assert_eq!(reminders(&[(12, 0.001, 0.0)]), [(10, Reminder::Quiet)]);
    }

    #[test]
    fn a_next_call_starts_the_count_over() {
        let found = reminders(&[(5, 0.3, 0.3), (4, 0.0, 0.0), (5, 0.3, 0.3), (4, 0.0, 0.0)]);
        assert_eq!(found, [(8, Reminder::CallOver), (17, Reminder::CallOver)]);
    }
}
