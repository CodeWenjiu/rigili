use std::time::Duration;

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

pub const COUNT: usize = 300;
pub const COLS: usize = 3;
pub const ROW_HEIGHT: f32 = 190.;
pub const WIDTH: u32 = 224;
pub const HEIGHT: u32 = 126;

#[derive(Default)]
pub struct ScrollProbe {
    last: Duration,
    longest_gap: Duration,
    max_offset: f32,
    updates: u32,
}

impl ScrollProbe {
    pub fn step(&mut self, elapsed: Duration, actual: f32) -> Option<f32> {
        self.longest_gap = self.longest_gap.max(elapsed - self.last);
        self.last = elapsed;
        self.max_offset = self.max_offset.max(actual);
        if elapsed >= Duration::from_secs(10) {
            eprintln!(
                "PROBE done {} {} {}",
                self.max_offset,
                self.updates,
                self.longest_gap.as_millis()
            );
            return None;
        }
        self.updates += 1;
        Some(offset(elapsed))
    }
}

fn offset(elapsed: Duration) -> f32 {
    let seconds = elapsed.as_secs_f32().min(10.);
    (seconds.min(10. - seconds) * 1440.).round()
}

pub fn title(index: usize) -> String {
    let topics = [
        "城市漫步",
        "日落航拍",
        "山间骑行",
        "夏日列车",
        "海边露营",
        "高原星空",
    ];
    format!(
        "{} · 旅行日记 第 {} 集",
        topics[index % topics.len()],
        index + 1
    )
}

pub fn meta(index: usize) -> String {
    format!(
        "旅行者 {:02}    {} 万播放    {:02}:{:02}",
        index % 32,
        1 + index % 93,
        1 + index % 22,
        index * 7 % 60
    )
}

pub fn cover(index: usize) -> Vec<u8> {
    let mut rgba = Vec::with_capacity((WIDTH * HEIGHT * 4) as usize);
    let n = index as i32;
    let tint = (n * 47 % 128) as u8;
    for y in 0..HEIGHT as i32 {
        for x in 0..WIDTH as i32 {
            let ridge = |period: i32| ((x + n * 13) % (2 * period) - period).abs();
            let grain = ((x * 79 + y * 41 + n * 7) % 9) as u8;
            let color = if y > 112 - ridge(68) / 3 {
                [16 + grain, 35 + tint / 5, 46 + grain]
            } else if y > 96 - ridge(47) / 2 - ridge(18) / 3 {
                [45 + tint / 4, 69 + grain, 86 + tint / 3]
            } else if y > 78 - ridge(62) / 2 {
                [102 + tint / 3, 108 + grain, 145 + tint / 4]
            } else if (x - 40 - n * 31 % 144).pow(2) + (y - 34).pow(2) < 196 {
                [255, 237, 193]
            } else {
                [
                    60 + tint / 2 + y as u8 + grain,
                    105 + y as u8,
                    197 - tint / 3 + grain,
                ]
            };
            rgba.extend_from_slice(&[color[0], color[1], color[2], 255]);
        }
    }
    rgba
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_distance_in_both_directions() {
        for ms in 0..=5000 {
            let at = |t| offset(Duration::from_millis(t));
            assert_eq!(at(ms), at(10000 - ms));
            assert!((0.0..=7200.0).contains(&at(ms)));
        }
        assert_eq!(offset(Duration::from_secs(5)), 7200.);
        assert_eq!(offset(Duration::from_secs(11)), 0.);
    }

    #[test]
    fn records_stalls_and_previous_scroll_position_including_last_update() {
        let mut probe = ScrollProbe::default();
        for i in 0..10 {
            assert!(probe.step(Duration::from_secs(i), 0.).is_some());
        }
        assert_eq!(probe.step(Duration::from_millis(10100), 100.), None);
        assert_eq!(probe.updates, 10);
        assert_eq!(probe.max_offset, 100.);
        assert_eq!(probe.longest_gap, Duration::from_millis(1100));
    }

    #[test]
    fn cover_pixels_are_opaque_and_distinct() {
        let pixels = cover(COUNT - 1);
        assert_eq!(pixels.len(), (WIDTH * HEIGHT * 4) as usize);
        assert!(pixels.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
        assert_ne!(pixels, cover(0));
    }
}
