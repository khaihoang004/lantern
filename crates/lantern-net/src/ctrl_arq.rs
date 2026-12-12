use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// Extracts the top-level `"t"` command tag from a JSON control payload without heap allocation
/// and returns `true` for discrete/critical events that require Reliable + Ordered Mini-ARQ delivery.
///
/// High-frequency/idempotent controls (`abs`, `rel`, `wheel`, `pad`, `ping`, `pong`, `bye`) return `false`
/// so they stay Unreliable (latest-wins, zero HOL blocking).
pub fn is_reliable_ctrl_json(txt: &str) -> bool {
    let b = txt.as_bytes();
    let mut i = 0usize;
    let mut depth = 0i32;

    while i < b.len() {
        match b[i] {
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth -= 1;
                i += 1;
            }
            b'"' => {
                let start = i + 1;
                i += 1;
                let mut esc = false;
                while i < b.len() {
                    if esc {
                        esc = false;
                    } else if b[i] == b'\\' {
                        esc = true;
                    } else if b[i] == b'"' {
                        break;
                    }
                    i += 1;
                }
                let end = i;
                if i < b.len() {
                    i += 1;
                }
                if depth == 1 && &b[start..end] == b"t" {
                    let mut j = i;
                    while j < b.len() && b[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < b.len() && b[j] == b':' {
                        j += 1;
                        while j < b.len() && b[j].is_ascii_whitespace() {
                            j += 1;
                        }
                        if j < b.len() && b[j] == b'"' {
                            let val_start = j + 1;
                            j += 1;
                            while j < b.len() && b[j] != b'"' {
                                if b[j] == b'\\' && j + 1 < b.len() {
                                    j += 2;
                                } else {
                                    j += 1;
                                }
                            }
                            let tag = &b[val_start..j.min(b.len())];
                            return !matches!(
                                tag,
                                b"abs" | b"rel" | b"wheel" | b"pad" | b"ping" | b"pong" | b"bye"
                            );
                        }
                    }
                }
            }
            _ => i += 1,
        }
    }
    true
}

struct PendingCtrl {
    payload: String,
    last_tx: Instant,
    retries: u8,
}

/// Sender-side Selective Mini-ARQ queue with RTT-adaptive RTO and SACK bitmap handling.
pub struct CtrlArqSender {
    next_seq: u32,
    in_flight: BTreeMap<u32, PendingCtrl>,
    rto_ms: u64,
}

impl Default for CtrlArqSender {
    fn default() -> Self {
        Self::new()
    }
}

impl CtrlArqSender {
    pub fn new() -> Self {
        Self {
            next_seq: 1,
            in_flight: BTreeMap::new(),
            rto_ms: 55,
        }
    }

    pub fn update_rtt(&mut self, rtt_ms: u32) {
        self.rto_ms = ((rtt_ms as u64 * 3) / 2 + 15).clamp(25, 600);
    }

    pub fn enqueue(&mut self, payload: String, now: Instant) -> u32 {
        if self.in_flight.len() >= 64 {
            if let Some(&oldest) = self.in_flight.keys().next() {
                self.in_flight.remove(&oldest);
            }
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1).max(1);
        self.in_flight.insert(
            seq,
            PendingCtrl {
                payload,
                last_tx: now,
                retries: 0,
            },
        );
        seq
    }

    pub fn on_ack(&mut self, cum_ack: u32, sack_mask: u64) {
        self.in_flight.retain(|&seq, _| {
            if seq <= cum_ack {
                return false;
            }
            let diff = seq - cum_ack;
            if diff <= 64 {
                let bit = diff - 1;
                if (sack_mask & (1u64 << bit)) != 0 {
                    return false;
                }
            }
            true
        });
    }

    pub fn poll_retransmits(&mut self, now: Instant) -> Vec<(u32, String)> {
        let mut due = Vec::new();
        let mut expired = Vec::new();

        for (&seq, entry) in &mut self.in_flight {
            let wait_ms = match entry.retries {
                0..=1 => self.rto_ms,
                2..=3 => (self.rto_ms * 3) / 2,
                _ => self.rto_ms * 2,
            };
            if now.duration_since(entry.last_tx) >= Duration::from_millis(wait_ms) {
                if entry.retries >= 6 {
                    expired.push(seq);
                } else {
                    entry.retries += 1;
                    entry.last_tx = now;
                    due.push((seq, entry.payload.clone()));
                }
            }
        }
        for seq in expired {
            self.in_flight.remove(&seq);
        }
        due
    }

    pub fn pending_count(&self) -> usize {
        self.in_flight.len()
    }
}

/// Receiver-side Selective Mini-ARQ reorder buffer emitting cumulative + 64-bit SACK ACKs.
pub struct CtrlArqReceiver {
    delivered_seq: u32,
    reorder_buf: BTreeMap<u32, String>,
    reorder_since: Option<Instant>,
    stale_gap_ms: u64,
}

impl Default for CtrlArqReceiver {
    fn default() -> Self {
        Self::new()
    }
}

impl CtrlArqReceiver {
    pub fn new() -> Self {
        Self {
            delivered_seq: 0,
            reorder_buf: BTreeMap::new(),
            reorder_since: None,
            stale_gap_ms: 280,
        }
    }

    pub fn update_rtt(&mut self, rtt_ms: u32) {
        self.stale_gap_ms = ((rtt_ms as u64).saturating_mul(2) + 180).clamp(280, 900);
    }

    pub fn ack_state(&self) -> (u32, u64) {
        let mut mask = 0u64;
        for &k in self.reorder_buf.keys() {
            if k > self.delivered_seq {
                let diff = k - self.delivered_seq;
                if diff <= 64 {
                    mask |= 1u64 << (diff - 1);
                }
            }
        }
        (self.delivered_seq, mask)
    }

    pub fn on_packet(
        &mut self,
        seq: u32,
        payload: String,
        now: Instant,
    ) -> (Vec<String>, (u32, u64)) {
        if seq == 0 {
            return (vec![payload], self.ack_state());
        }
        if seq <= self.delivered_seq {
            return (Vec::new(), self.ack_state());
        }
        if seq == self.delivered_seq + 1 {
            let mut out = vec![payload];
            self.delivered_seq = seq;
            while let Some(next_pl) = self.reorder_buf.remove(&(self.delivered_seq + 1)) {
                self.delivered_seq += 1;
                out.push(next_pl);
            }
            self.reorder_since = if self.reorder_buf.is_empty() {
                None
            } else {
                Some(now)
            };
            return (out, self.ack_state());
        }
        if seq <= self.delivered_seq.saturating_add(64) {
            self.reorder_buf.entry(seq).or_insert(payload);
            self.reorder_since.get_or_insert(now);
        }
        (Vec::new(), self.ack_state())
    }

    pub fn flush_stale_gap(&mut self, now: Instant) -> Vec<String> {
        let Some(since) = self.reorder_since else {
            return Vec::new();
        };
        if now.duration_since(since) < Duration::from_millis(self.stale_gap_ms)
            || self.reorder_buf.is_empty()
        {
            return Vec::new();
        }
        let Some((&first_seq, _)) = self.reorder_buf.iter().next() else {
            self.reorder_since = None;
            return Vec::new();
        };
        let mut out = Vec::new();
        if let Some(first_pl) = self.reorder_buf.remove(&first_seq) {
            self.delivered_seq = first_seq;
            out.push(first_pl);
            while let Some(next_pl) = self.reorder_buf.remove(&(self.delivered_seq + 1)) {
                self.delivered_seq += 1;
                out.push(next_pl);
            }
        }
        self.reorder_since = if self.reorder_buf.is_empty() {
            None
        } else {
            Some(now)
        };
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_3_class_traffic_correctly() {
        assert!(!is_reliable_ctrl_json(r#"{"t":"abs","x":10,"y":20}"#));
        assert!(!is_reliable_ctrl_json(r#"{"t": "rel", "dx": 5, "dy": -2}"#));
        assert!(!is_reliable_ctrl_json(r#"{"t":"wheel","dy":120}"#));
        assert!(!is_reliable_ctrl_json(r#"{"t":"pad","btns":1,"lt":0,"rt":0}"#));
        assert!(!is_reliable_ctrl_json(r#"{"t":"ping","ts":1234}"#));
        assert!(!is_reliable_ctrl_json(r#"{"t":"pong","ts":1234}"#));
        assert!(!is_reliable_ctrl_json(r#"{"t":"bye"}"#));

        assert!(is_reliable_ctrl_json(r#"{"t":"btn","b":1,"d":false}"#));
        assert!(is_reliable_ctrl_json(r#"{"t":"key","vk":65,"d":false}"#));
        assert!(is_reliable_ctrl_json(r#"{"text":"\"t\":\"abs\"","t":"text"}"#));
        assert!(is_reliable_ctrl_json(r#"{"t":"clip","text":"hello"}"#));
        assert!(is_reliable_ctrl_json(r#"{"t":"get_clip"}"#));
        assert!(is_reliable_ctrl_json(r#"{"t":"start","w":1920,"h":1080,"fps":60,"bitrate":8000}"#));
        assert!(is_reliable_ctrl_json(r#"{"t":"abr","kbps":4500}"#));
        assert!(is_reliable_ctrl_json(r#"{"t":"idr"}"#));
    }

    #[test]
    fn arq_recovers_dropped_keyup_and_preserves_order_with_sack() {
        let t0 = Instant::now();
        let mut tx = CtrlArqSender::new();
        let mut rx = CtrlArqReceiver::new();

        let s1 = tx.enqueue(r#"{"t":"key","vk":65,"d":true}"#.into(), t0);
        let s2 = tx.enqueue(r#"{"t":"key","vk":65,"d":false}"#.into(), t0);
        let s3 = tx.enqueue(r#"{"t":"btn","b":1,"d":true}"#.into(), t0);
        assert_eq!((s1, s2, s3), (1, 2, 3));

        // seq 1 arrives, seq 2 is dropped on the wire, seq 3 arrives out of order
        let (d1, (cum1, sack1)) = rx.on_packet(s1, r#"{"t":"key","vk":65,"d":true}"#.into(), t0);
        assert_eq!(d1.len(), 1);
        assert_eq!((cum1, sack1), (1, 0));
        tx.on_ack(cum1, sack1);

        let (d3, (cum3, sack3)) = rx.on_packet(s3, r#"{"t":"btn","b":1,"d":true}"#.into(), t0);
        assert!(d3.is_empty());
        assert_eq!(cum3, 1);
        assert_eq!(sack3, 0b10); // seq 3 == cum(1) + 2 -> bit 1
        tx.on_ack(cum3, sack3);
        assert_eq!(tx.pending_count(), 1); // only seq 2 remains unacked

        // Retransmit due after default 55ms RTO -> recovers seq 2 only
        let retx = tx.poll_retransmits(t0 + Duration::from_millis(60));
        assert_eq!(retx.len(), 1);
        assert_eq!(retx[0].0, 2);

        let (d2, (cum_final, sack_final)) = rx.on_packet(retx[0].0, retx[0].1.clone(), t0 + Duration::from_millis(65));
        assert_eq!(
            d2,
            vec![
                r#"{"t":"key","vk":65,"d":false}"#.to_string(),
                r#"{"t":"btn","b":1,"d":true}"#.to_string(),
            ]
        );
        assert_eq!((cum_final, sack_final), (3, 0));
        tx.on_ack(cum_final, sack_final);
        assert_eq!(tx.pending_count(), 0);
    }

    #[test]
    fn arq_deduplicates_retransmitted_packets_and_still_acks() {
        let t0 = Instant::now();
        let mut rx = CtrlArqReceiver::new();
        let (d1, ack1) = rx.on_packet(1, r#"{"t":"btn","b":1,"d":true}"#.into(), t0);
        assert_eq!(d1.len(), 1);
        assert_eq!(ack1, (1, 0));

        let (dup, ack_dup) = rx.on_packet(1, r#"{"t":"btn","b":1,"d":true}"#.into(), t0 + Duration::from_millis(20));
        assert!(dup.is_empty());
        assert_eq!(ack_dup, (1, 0));
    }

    #[test]
    fn arq_stale_gap_flushes_after_timeout_without_deadlock() {
        let t0 = Instant::now();
        let mut rx = CtrlArqReceiver::new();
        let (d1, _) = rx.on_packet(1, "cmd1".into(), t0);
        assert_eq!(d1, vec!["cmd1"]);

        let (d3, _) = rx.on_packet(3, "cmd3".into(), t0 + Duration::from_millis(10));
        assert!(d3.is_empty());
        assert!(rx.flush_stale_gap(t0 + Duration::from_millis(200)).is_empty());

        let flushed = rx.flush_stale_gap(t0 + Duration::from_millis(500));
        assert_eq!(flushed, vec!["cmd3"]);
        assert_eq!(rx.ack_state(), (3, 0));
    }

    #[test]
    fn arq_scales_stale_gap_for_high_rtt_links() {
        let t0 = Instant::now();
        let mut rx = CtrlArqReceiver::new();
        rx.update_rtt(220); // stale_gap = 220*2 + 180 = 620ms
        let _ = rx.on_packet(1, "cmd1".into(), t0);
        let _ = rx.on_packet(3, "cmd3".into(), t0 + Duration::from_millis(10));

        assert!(rx.flush_stale_gap(t0 + Duration::from_millis(310)).is_empty());
        let flushed = rx.flush_stale_gap(t0 + Duration::from_millis(650));
        assert_eq!(flushed, vec!["cmd3"]);
    }
}
