//! Adaptive XOR FEC suppressor: keeps parity at 0 % (`group_size = 0`) on clean LAN links
//! and activates block XOR parity (`6` = 16.7 %, `4` = 25 %) on sustained packet loss or
//! network frame drops, stepping back down after 6 clean telemetry windows (~3 s).

use crate::telemetry::TelemetryDelta;

#[derive(Debug, Default)]
pub struct FecController {
    wan_mode: bool,
    group_size: u8,
    clean_reports: u16,
    last_seq: Option<u32>,
}

impl FecController {
    pub fn new(wan_mode: bool) -> Self {
        Self { wan_mode, ..Self::default() }
    }

    pub fn group_size(&self) -> u8 {
        self.group_size
    }

    pub fn reset(&mut self) {
        self.group_size = 0;
        self.clean_reports = 0;
        self.last_seq = None;
    }

    pub fn on_delta(&mut self, d: &TelemetryDelta) -> u8 {
        if self.last_seq == Some(d.raw.seq) {
            return self.group_size;
        }
        self.last_seq = Some(d.raw.seq);
        self.update(d.pkts_expected, d.pkts_missing_orig, d.drops_net)
    }

    pub fn update(&mut self, dexp: u32, dmiss: u32, ddrops: u32) -> u8 {
        let dmiss = dmiss.min(dexp);
        let loss = if dexp >= 40 { dmiss as f64 / dexp as f64 } else { 0.0 };

        if loss >= 0.05 || ddrops > 0 {
            self.clean_reports = 0;
            self.group_size = 4;
        } else if loss >= (if self.wan_mode { 0.01 } else { 0.02 }) {
            self.clean_reports = 0;
            if self.group_size == 0 {
                self.group_size = 6;
            }
        } else if self.group_size > 0 {
            self.clean_reports += 1;
            if self.clean_reports >= 6 {
                self.clean_reports = 0;
                self.group_size = match self.group_size {
                    4 => 6,
                    _ => 0,
                };
            }
        }
        self.group_size
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wan_enables_parity_at_one_percent() {
        let mut fec = FecController::new(true);
        assert_eq!(fec.update(1000, 9, 0), 0);
        assert_eq!(fec.update(1000, 10, 0), 6);
    }

    #[test]
    fn fec_controller_adapts_and_suppresses_on_clean_link() {
        let mut fec = FecController::default();
        assert_eq!(fec.update(1000, 0, 0), 0);
        assert_eq!(fec.update(1000, 5, 0), 0); // 0.5% < 2%
        assert_eq!(fec.update(1000, 25, 0), 6); // 2.5% -> 16.7%
        assert_eq!(fec.update(1000, 55, 1), 4); // >=5% / drop -> 25%
        for _ in 0..5 {
            assert_eq!(fec.update(1000, 0, 0), 4);
        }
        assert_eq!(fec.update(1000, 0, 0), 6);
        for _ in 0..5 {
            assert_eq!(fec.update(1000, 0, 0), 6);
        }
        assert_eq!(fec.update(1000, 0, 0), 0);
    }
}
