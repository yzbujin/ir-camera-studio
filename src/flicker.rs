use std::collections::VecDeque;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlickerMode {
    /// 智能去闪烁（默认开启）：自动识别红外补光亮帧与环境暗帧，仅保留亮帧，丢帧时自动恢复相位
    SmartAuto,
    /// 隔帧抽取（保留偶数帧，与原版 frameCount % 2 一致）
    EveryOtherEven,
    /// 隔帧抽取（保留奇数帧，当偶数帧为暗帧时可切换）
    EveryOtherOdd,
    /// 关闭（显示全部原始帧）
    Off,
}

impl FlickerMode {
    pub const ALL: &'static [(FlickerMode, &'static str)] = &[
        (FlickerMode::SmartAuto, "智能去闪烁 (推荐)"),
        (FlickerMode::EveryOtherEven, "隔帧抽取 (偶数帧)"),
        (FlickerMode::EveryOtherOdd, "隔帧抽取 (奇数帧)"),
        (FlickerMode::Off, "关闭 (全部原始帧)"),
    ];

    pub fn short_label(self) -> &'static str {
        match self {
            FlickerMode::SmartAuto => "去闪烁: 智能",
            FlickerMode::EveryOtherEven => "去闪烁: 偶数帧",
            FlickerMode::EveryOtherOdd => "去闪烁: 奇数帧",
            FlickerMode::Off => "去闪烁: 关闭",
        }
    }
}

pub struct AntiFlickerFilter {
    history: VecDeque<(u64, f32)>,
    even_ema: Option<f32>,
    odd_ema: Option<f32>,
    consecutive_skipped: u32,
    pub kept_count: u64,
    pub skipped_count: u64,
    pub flicker_detected: bool,
    pub last_luma: f32,
}

impl AntiFlickerFilter {
    pub fn new() -> Self {
        Self {
            history: VecDeque::with_capacity(16),
            even_ema: None,
            odd_ema: None,
            consecutive_skipped: 0,
            kept_count: 0,
            skipped_count: 0,
            flicker_detected: false,
            last_luma: 0.0,
        }
    }

    pub fn reset(&mut self) {
        self.history.clear();
        self.even_ema = None;
        self.odd_ema = None;
        self.consecutive_skipped = 0;
        self.kept_count = 0;
        self.skipped_count = 0;
        self.flicker_detected = false;
        self.last_luma = 0.0;
    }

    /// Evaluates whether the incoming frame should be kept (displayed & recorded) or skipped.
    pub fn should_keep(
        &mut self,
        mode: FlickerMode,
        is_ir_camera: bool,
        frame_seq: u64,
        mean_luma: f32,
    ) -> bool {
        self.last_luma = mean_luma;

        if !is_ir_camera || mode == FlickerMode::Off {
            self.flicker_detected = false;
            self.consecutive_skipped = 0;
            self.kept_count += 1;
            return true;
        }

        match mode {
            FlickerMode::Off => {
                self.kept_count += 1;
                true
            }
            FlickerMode::EveryOtherEven => {
                self.flicker_detected = true;
                let keep = frame_seq % 2 == 0;
                if keep {
                    self.kept_count += 1;
                } else {
                    self.skipped_count += 1;
                }
                keep
            }
            FlickerMode::EveryOtherOdd => {
                self.flicker_detected = true;
                let keep = frame_seq % 2 == 1;
                if keep {
                    self.kept_count += 1;
                } else {
                    self.skipped_count += 1;
                }
                keep
            }
            FlickerMode::SmartAuto => self.eval_smart_auto(frame_seq, mean_luma),
        }
    }

    fn eval_smart_auto(&mut self, frame_seq: u64, luma: f32) -> bool {
        let prev_luma = self.history.back().map(|&(_, l)| l);
        self.history.push_back((frame_seq, luma));
        if self.history.len() > 12 {
            self.history.pop_front();
        }

        let alpha = 0.28f32;
        if frame_seq % 2 == 0 {
            self.even_ema = Some(match self.even_ema {
                Some(e) => e * (1.0 - alpha) + luma * alpha,
                None => luma,
            });
        } else {
            self.odd_ema = Some(match self.odd_ema {
                Some(o) => o * (1.0 - alpha) + luma * alpha,
                None => luma,
            });
        }

        // Warm-up on first 2 frames: skip pitch-black first frame (<0.015) to avoid startup flash
        if self.history.len() == 1 {
            if luma < 0.015 {
                self.skipped_count += 1;
                self.consecutive_skipped += 1;
                return false;
            }
            self.kept_count += 1;
            self.consecutive_skipped = 0;
            return true;
        }
        if self.history.len() == 2 {
            let keep = prev_luma.map(|p| luma >= p - 0.01).unwrap_or(true);
            if keep {
                self.kept_count += 1;
                self.consecutive_skipped = 0;
            } else {
                self.skipped_count += 1;
                self.consecutive_skipped += 1;
            }
            return keep;
        }

        // Compute recent min/max across the last 8 frames
        let recent_n = self.history.len().min(8);
        let mut win_min = f32::MAX;
        let mut win_max = f32::MIN;
        for &(_, l) in self.history.iter().rev().take(recent_n) {
            if l < win_min {
                win_min = l;
            }
            if l > win_max {
                win_max = l;
            }
        }
        let spread = win_max - win_min;
        let mid = 0.5 * (win_min + win_max);

        // Count sign alternations in consecutive frame deltas to confirm strobe flicker
        let mut alt_pairs = 0u32;
        let mut total_pairs = 0u32;
        let lumas: Vec<f32> = self.history.iter().rev().take(recent_n).map(|&(_, l)| l).collect();
        for w in lumas.windows(3) {
            let d0 = w[0] - w[1];
            let d1 = w[1] - w[2];
            if d0.abs() > 0.004 && d1.abs() > 0.004 {
                total_pairs += 1;
                if d0 * d1 < 0.0 {
                    alt_pairs += 1;
                }
            }
        }
        let is_alternating = total_pairs >= 2 && alt_pairs * 2 >= total_pairs;

        let parity_diff = match (self.even_ema, self.odd_ema) {
            (Some(e), Some(o)) => (e - o).abs(),
            _ => 0.0,
        };

        let keep = if spread > 0.020 && (is_alternating || parity_diff > 0.012) {
            // Clear IR LED ON/OFF strobe detected: keep bright frames instantaneously!
            // This handles USB dropped frames (phase flips) with zero lag!
            self.flicker_detected = true;
            luma >= mid
        } else if parity_diff > 0.004 && is_alternating {
            // Subtle strobe (e.g., strong ambient daylight): lock onto the brighter parity
            self.flicker_detected = true;
            let keep_even = self.even_ema.unwrap_or(0.0) >= self.odd_ema.unwrap_or(0.0);
            (frame_seq % 2 == 0) == keep_even
        } else {
            // No flicker detected (e.g., continuous IR illuminator or lens covered)
            self.flicker_detected = false;
            true
        };

        // Safety guard: never skip > 3 consecutive frames (e.g. sudden scene darkening / hand over lens)
        let final_keep = if !keep && self.consecutive_skipped >= 3 {
            true
        } else {
            keep
        };

        if final_keep {
            self.consecutive_skipped = 0;
            self.kept_count += 1;
        } else {
            self.consecutive_skipped += 1;
            self.skipped_count += 1;
        }
        final_keep
    }
}
