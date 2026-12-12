use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameLossSnapshot {
    pub chunks_received: u32,
    pub chunks_lost: u32,
    pub video_frames_completed: u32,
    pub video_frames_dropped: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbrState {
    Normal,
    Congested,
    Recovering,
}

#[derive(Clone, Copy, Debug)]
pub struct AbrDecision {
    pub new_bitrate_kbps: Option<u32>,
    pub new_fec_pct: Option<u8>,
    pub fec_pct: u8,
    pub request_idr: bool,
    pub loss_pct: f32,
    pub rtt_ms: u32,
    pub min_rtt_ms: u32,
    pub state: AbrState,
}

/// Delay + Loss Adaptive Bitrate (GCC-lite AIMD) controller with Adaptive FEC control.
pub struct AbrController {
    min_kbps: u32,
    max_kbps: u32,
    current_kbps: u32,
    last_sent_kbps: u32,
    min_rtt_ms: Option<u32>,
    min_rtt_seen_at: Option<Instant>,
    ewma_rtt_ms: Option<f32>,
    last_rtt_ms: u32,
    ewma_loss_pct: f32,
    fec_pct: u8,
    last_sent_fec_pct: u8,
    fec_clean_ticks: u32,
    clean_ticks: u32,
    last_idr_at: Option<Instant>,
    state: AbrState,
}

impl AbrController {
    /// Returns the video encoder bitrate budget after reserving headroom for `fec_pct` parity overhead
    /// so enabling Adaptive FEC never inflates total wire bitrate during congestion.
    pub fn video_kbps_for_fec(total_kbps: u32, fec_pct: u8) -> u32 {
        let denom = 100u64 + fec_pct as u64;
        ((total_kbps as u64 * 100) / denom).max(400) as u32
    }

    /// Creates an ABR controller capped at `initial_max_kbps` with a 400 kbps floor.
    pub fn new(initial_max_kbps: u32) -> Self {
        let max_kbps = initial_max_kbps.clamp(400, 50_000);
        let min_kbps = 400.min(max_kbps);
        Self {
            min_kbps,
            max_kbps,
            current_kbps: max_kbps,
            last_sent_kbps: max_kbps,
            min_rtt_ms: None,
            min_rtt_seen_at: None,
            ewma_rtt_ms: None,
            last_rtt_ms: 0,
            ewma_loss_pct: 0.0,
            fec_pct: 0,
            last_sent_fec_pct: 0,
            fec_clean_ticks: 0,
            clean_ticks: 0,
            last_idr_at: None,
            state: AbrState::Normal,
        }
    }

    /// Updates the user-selected quality ceiling (e.g. when a new `start` preset is sent).
    pub fn set_user_cap(&mut self, max_kbps: u32) {
        self.max_kbps = max_kbps.clamp(400, 50_000);
        self.min_kbps = 400.min(self.max_kbps);
        self.current_kbps = self.max_kbps;
        self.last_sent_kbps = self.current_kbps;
        self.clean_ticks = 0;
        self.state = AbrState::Normal;
    }

    /// Records a newly measured RTT sample (ms), updating smoothed EWMA and rolling baseline `min_rtt_ms`.
    pub fn on_rtt_sample(&mut self, rtt_ms: u32, now: Instant) {
        let sample = rtt_ms.min(5000);
        self.last_rtt_ms = sample;
        self.ewma_rtt_ms = Some(match self.ewma_rtt_ms {
            None => sample as f32,
            Some(prev) if sample as f32 > prev => prev * 0.55 + sample as f32 * 0.45,
            Some(prev) => prev * 0.75 + sample as f32 * 0.25,
        });

        match (self.min_rtt_ms, self.min_rtt_seen_at) {
            (None, _) => {
                self.min_rtt_ms = Some(sample);
                self.min_rtt_seen_at = Some(now);
            }
            (Some(cur_min), _) if sample <= cur_min => {
                self.min_rtt_ms = Some(sample);
                self.min_rtt_seen_at = Some(now);
            }
            (Some(cur_min), Some(seen_at))
                if now.duration_since(seen_at) >= Duration::from_secs(15) =>
            {
                let drift = ((sample - cur_min) / 8).max(1);
                self.min_rtt_ms = Some(cur_min + drift);
                self.min_rtt_seen_at = Some(now);
            }
            _ => {}
        }
    }

    /// Evaluates one interval (typically 500ms) of frame/chunk loss and RTT inflation.
    pub fn on_interval(&mut self, snap: FrameLossSnapshot, now: Instant) -> AbrDecision {
        let total = snap.chunks_received.saturating_add(snap.chunks_lost);
        let loss_pct = if total > 0 {
            snap.chunks_lost as f32 * 100.0 / total as f32
        } else {
            0.0
        };
        let rtt_delta = match (self.ewma_rtt_ms, self.min_rtt_ms) {
            (Some(ewma), Some(min_rtt)) => (ewma - min_rtt as f32).max(0.0),
            _ => 0.0,
        };
        let min_rtt_f = self.min_rtt_ms.unwrap_or(0) as f32;
        let rtt_congestion_thresh = (min_rtt_f * 0.35).max(45.0);
        let rtt_drop_thresh = (min_rtt_f * 0.20).max(25.0);
        let rtt_recover_thresh = (min_rtt_f * 0.18).max(20.0);

        if loss_pct >= 8.0 || snap.video_frames_dropped >= 3 {
            self.current_kbps = (self.current_kbps.saturating_mul(65) / 100).max(self.min_kbps);
            self.clean_ticks = 0;
            self.state = AbrState::Congested;
        } else if loss_pct >= 3.0
            || rtt_delta >= rtt_congestion_thresh
            || (snap.video_frames_dropped >= 1 && rtt_delta >= rtt_drop_thresh)
        {
            self.current_kbps = (self.current_kbps.saturating_mul(78) / 100).max(self.min_kbps);
            self.clean_ticks = 0;
            self.state = AbrState::Congested;
        } else if loss_pct < 1.0
            && snap.video_frames_dropped == 0
            && rtt_delta < rtt_recover_thresh
            && snap.chunks_received > 0
        {
            self.clean_ticks = self.clean_ticks.saturating_add(1);
            if self.clean_ticks >= 4 {
                let step = (self.current_kbps / 10).max(250);
                self.current_kbps = self.current_kbps.saturating_add(step).min(self.max_kbps);
                self.clean_ticks = 2;
                self.state = if self.current_kbps < self.max_kbps {
                    AbrState::Recovering
                } else {
                    AbrState::Normal
                };
            }
        } else {
            self.clean_ticks = 0;
        }

        let request_idr = snap.video_frames_dropped > 0
            && self
                .last_idr_at
                .map(|t| now.duration_since(t) >= Duration::from_millis(650))
                .unwrap_or(true);
        if request_idr {
            self.last_idr_at = Some(now);
        }

        let mut new_bitrate_kbps = None;
        if self.current_kbps != self.last_sent_kbps {
            let diff_pct =
                (self.current_kbps.abs_diff(self.last_sent_kbps) * 100) / self.last_sent_kbps.max(1);
            if diff_pct >= 5
                || self.current_kbps == self.min_kbps
                || self.current_kbps == self.max_kbps
            {
                self.last_sent_kbps = self.current_kbps;
                new_bitrate_kbps = Some(self.current_kbps);
            }
        }

        if total > 0 {
            self.ewma_loss_pct = self.ewma_loss_pct * 0.65 + loss_pct * 0.35;
        } else {
            self.ewma_loss_pct *= 0.85;
        }
        let target_fec: u8 = if loss_pct >= 8.0 || self.ewma_loss_pct >= 7.0 {
            30
        } else if loss_pct >= 3.0 || self.ewma_loss_pct >= 2.5 {
            25
        } else if loss_pct >= 0.5 || self.ewma_loss_pct >= 0.5 || snap.video_frames_dropped >= 1 {
            15
        } else {
            0
        };
        if target_fec > self.fec_pct {
            self.fec_pct = target_fec;
            self.fec_clean_ticks = 0;
        } else if target_fec < self.fec_pct {
            self.fec_clean_ticks = self.fec_clean_ticks.saturating_add(1);
            if self.fec_clean_ticks >= 3 {
                self.fec_pct = target_fec;
                self.fec_clean_ticks = 0;
            }
        } else {
            self.fec_clean_ticks = 0;
        }
        let new_fec_pct = if self.fec_pct != self.last_sent_fec_pct {
            self.last_sent_fec_pct = self.fec_pct;
            Some(self.fec_pct)
        } else {
            None
        };

        AbrDecision {
            new_bitrate_kbps,
            new_fec_pct,
            fec_pct: self.fec_pct,
            request_idr,
            loss_pct,
            rtt_ms: self.last_rtt_ms,
            min_rtt_ms: self.min_rtt_ms.unwrap_or(0),
            state: self.state,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abr_reacts_early_to_rtt_inflation_before_packet_loss() {
        let mut abr = AbrController::new(10_000);
        let t0 = Instant::now();
        abr.on_rtt_sample(20, t0);
        abr.on_rtt_sample(20, t0 + Duration::from_millis(500));

        // Zero loss, but RTT spikes enough for EWMA - min_rtt >= 45ms
        for i in 1..=6u64 {
            abr.on_rtt_sample(140, t0 + Duration::from_millis(500 + i * 50));
        }
        let d = abr.on_interval(
            FrameLossSnapshot {
                chunks_received: 120,
                chunks_lost: 0,
                video_frames_completed: 30,
                video_frames_dropped: 0,
            },
            t0 + Duration::from_millis(1000),
        );
        assert_eq!(d.state, AbrState::Congested);
        assert_eq!(d.new_bitrate_kbps, Some(7_800));
        assert!(!d.request_idr);
    }

    #[test]
    fn abr_drops_fast_on_loss_requests_idr_with_cooldown_and_recovers_gradually() {
        let mut abr = AbrController::new(6_000);
        let t0 = Instant::now();
        abr.on_rtt_sample(25, t0);

        // Severe loss (>= 8%): cuts bitrate by 35% and requests IDR
        let d1 = abr.on_interval(
            FrameLossSnapshot {
                chunks_received: 90,
                chunks_lost: 10,
                video_frames_completed: 20,
                video_frames_dropped: 3,
            },
            t0 + Duration::from_millis(500),
        );
        assert_eq!(d1.state, AbrState::Congested);
        assert_eq!(d1.new_bitrate_kbps, Some(3_900));
        assert!(d1.request_idr);

        // Inside 650ms IDR cooldown: no duplicate IDR request
        let d2 = abr.on_interval(
            FrameLossSnapshot {
                chunks_received: 95,
                chunks_lost: 5,
                video_frames_completed: 25,
                video_frames_dropped: 1,
            },
            t0 + Duration::from_millis(900),
        );
        assert!(!d2.request_idr);
        assert_eq!(d2.new_bitrate_kbps, Some(3_042));

        // Clean recovery after 4 clean intervals -> +10%
        let mut recovered = None;
        for step in 1..=5u64 {
            let now = t0 + Duration::from_millis(1500 + step * 500);
            abr.on_rtt_sample(26, now);
            let d = abr.on_interval(
                FrameLossSnapshot {
                    chunks_received: 120,
                    chunks_lost: 0,
                    video_frames_completed: 30,
                    video_frames_dropped: 0,
                },
                now,
            );
            if d.new_bitrate_kbps.is_some() {
                recovered = Some(d);
            }
        }
        let rec = recovered.expect("should step bitrate up after clean window");
        assert_eq!(rec.state, AbrState::Recovering);
        assert!(rec.new_bitrate_kbps.unwrap() > 3_042);
    }

    #[test]
    fn abr_respects_user_cap_updates() {
        let mut abr = AbrController::new(6_000);
        let t0 = Instant::now();
        abr.set_user_cap(15_000);
        let d = abr.on_interval(
            FrameLossSnapshot {
                chunks_received: 100,
                chunks_lost: 10,
                video_frames_completed: 20,
                video_frames_dropped: 3,
            },
            t0 + Duration::from_millis(500),
        );
        assert_eq!(d.new_bitrate_kbps, Some(9_750));

        abr.set_user_cap(2_500);
        let d2 = abr.on_interval(
            FrameLossSnapshot {
                chunks_received: 100,
                chunks_lost: 0,
                video_frames_completed: 30,
                video_frames_dropped: 0,
            },
            t0 + Duration::from_millis(1000),
        );
        assert_eq!(d2.new_bitrate_kbps, None);
        assert_eq!(d2.state, AbrState::Normal);
    }

    #[test]
    fn abr_enables_adaptive_fec_on_loss_and_turns_off_when_clean() {
        let mut abr = AbrController::new(8_000);
        let t0 = Instant::now();
        abr.on_rtt_sample(20, t0);

        let clean = FrameLossSnapshot {
            chunks_received: 100,
            chunks_lost: 0,
            video_frames_completed: 30,
            video_frames_dropped: 0,
        };
        let d0 = abr.on_interval(clean, t0 + Duration::from_millis(500));
        assert_eq!(d0.fec_pct, 0);
        assert_eq!(d0.new_fec_pct, None);

        // Loss 4% -> turns on 25% FEC immediately
        let loss4 = FrameLossSnapshot {
            chunks_received: 96,
            chunks_lost: 4,
            video_frames_completed: 30,
            video_frames_dropped: 0,
        };
        let d1 = abr.on_interval(loss4, t0 + Duration::from_millis(1000));
        assert_eq!(d1.fec_pct, 25);
        assert_eq!(d1.new_fec_pct, Some(25));

        // Clean network holds FEC on during 6-tick hysteresis, then turns off
        let mut off_tick = None;
        for step in 1..=10u64 {
            let d = abr.on_interval(clean, t0 + Duration::from_millis(1000 + step * 500));
            if d.new_fec_pct == Some(0) {
                off_tick = Some(step);
                break;
            }
        }
        assert!(off_tick.is_some());
    }

    #[test]
    fn abr_tolerates_normal_jitter_on_high_rtt_intercontinental_link() {
        let mut abr = AbrController::new(2_500);
        let t0 = Instant::now();
        abr.on_rtt_sample(200, t0);

        let clean = FrameLossSnapshot {
            chunks_received: 90,
            chunks_lost: 0,
            video_frames_completed: 25,
            video_frames_dropped: 0,
        };
        // Intercontinental jitter between 200ms and 248ms with 0% loss must NOT falsely cut bitrate.
        for i in 1..=6u64 {
            abr.on_rtt_sample(200 + ((i % 2) * 48) as u32, t0 + Duration::from_millis(i * 150));
        }
        let d_normal = abr.on_interval(clean, t0 + Duration::from_millis(1000));
        assert_eq!(d_normal.state, AbrState::Normal);
        assert_eq!(d_normal.new_bitrate_kbps, None);

        // Sustained +95ms bloat (295ms) exceeds 0.35 * 200 = 70ms -> triggers Congested cut.
        for i in 1..=8u64 {
            abr.on_rtt_sample(295, t0 + Duration::from_millis(1000 + i * 50));
        }
        let d_bloat = abr.on_interval(clean, t0 + Duration::from_millis(1500));
        assert_eq!(d_bloat.state, AbrState::Congested);
        assert_eq!(d_bloat.new_bitrate_kbps, Some(1_950));
    }
}
