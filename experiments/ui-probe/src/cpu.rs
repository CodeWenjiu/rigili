use cpui::raw_window_handle::{
    HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle,
};
use cpui::{App, Appearance, Bitmap, Options, Shortcut, Ui};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};
use ui_probe::{COLS, COUNT, HEIGHT, ROW_HEIGHT, ScrollProbe, WIDTH, cover, meta, title};

struct Video {
    image: Bitmap,
    title: String,
    meta: String,
}

fn videos() -> Vec<Video> {
    (0..COUNT)
        .map(|i| Video {
            image: Bitmap::from_rgba(WIDTH, HEIGHT, cover(i)).expect("invalid fixture dimensions"),
            title: title(i),
            meta: meta(i),
        })
        .collect()
}

enum Phase {
    Interactive,
    Empty,
    Loading(Receiver<Vec<Video>>),
    Grid(Instant),
    Scroll(Instant),
    Done,
}

struct Gallery {
    phase: Phase,
    videos: Vec<Video>,
    selected: Option<usize>,
    probe: ScrollProbe,
    actual_offset: f32,
}

fn navigate(current: Option<usize>, key: char, first: usize) -> Option<usize> {
    if key == 'i' {
        return current.is_none().then_some(first.min(COUNT - 1));
    }
    let index = current?;
    Some(match key {
        'h' if index % COLS != 0 => index - 1,
        'l' if index % COLS + 1 < COLS && index + 1 < COUNT => index + 1,
        'j' if index + COLS < COUNT => index + COLS,
        'k' if index >= COLS => index - COLS,
        _ => index,
    })
}

impl Gallery {
    fn advance(&mut self, ui: &mut Ui<'_>) -> Option<f32> {
        match &self.phase {
            Phase::Empty => {
                let wayland = matches!(
                    ui.window_handle().map(|h| h.as_raw()),
                    Ok(RawWindowHandle::Wayland(_))
                ) && matches!(
                    ui.display_handle().map(|h| h.as_raw()),
                    Ok(RawDisplayHandle::Wayland(_))
                );
                eprintln!("PROBE wayland {wayland}");
                eprintln!("PROBE empty");
                let (sender, receiver) = channel();
                let waker = ui.waker();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(2));
                    if sender.send(videos()).is_ok() {
                        waker.wake();
                    }
                });
                self.phase = Phase::Loading(receiver);
            }
            Phase::Loading(rx) => {
                if let Ok(videos) = rx.try_recv() {
                    self.videos = videos;
                    let (width, height) = ui.window_size();
                    eprintln!("PROBE grid {width:.0} {height:.0} {:?}", ui.scale_factor());
                    self.phase = Phase::Grid(Instant::now());
                    ui.request_repaint_after(Duration::from_secs(3));
                }
            }
            Phase::Grid(start) => {
                let remaining = Duration::from_secs(3).saturating_sub(start.elapsed());
                if remaining.is_zero() {
                    eprintln!("PROBE scroll");
                    self.phase = Phase::Scroll(Instant::now());
                    ui.request_repaint();
                    return self.probe.step(Duration::ZERO, self.actual_offset);
                } else {
                    ui.request_repaint_after(remaining);
                }
            }
            Phase::Scroll(start) => {
                let target = self.probe.step(start.elapsed(), self.actual_offset);
                if target.is_some() {
                    ui.request_repaint();
                } else {
                    self.phase = Phase::Done;
                    ui.close_window();
                }
                return target;
            }
            Phase::Interactive | Phase::Done => {}
        }
        None
    }
}

impl App for Gallery {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        let target = self.advance(ui);
        let interactive = matches!(self.phase, Phase::Interactive);
        ui.row()
            .w_fill()
            .h(48)
            .px(8)
            .items_center()
            .justify_between()
            .children(|ui| {
                ui.text("Rigili   推荐");
                if interactive {
                    ui.text("I 切换选择　H J K L 移动").muted();
                }
                ui.text(format_args!("{COUNT} 个视频")).muted();
            });
        if self.videos.is_empty() {
            return;
        }
        let theme = ui.theme();
        let list = ui
            .list(COUNT / COLS)
            .row_height(ROW_HEIGHT)
            .fill()
            .show(|ui, row| {
                ui.row().fill().gap(0).children(|ui| {
                    for index in row * COLS..(row + 1) * COLS {
                        let video = &self.videos[index];
                        let selected = self.selected == Some(index);
                        let mut card = ui.column().w(240).h(ROW_HEIGHT).p(8).gap(4);
                        if selected {
                            card = card.bg(theme.background.mix(theme.accent, 0.32));
                        }
                        let content = |ui: &mut Ui<'_>| {
                            ui.image(&video.image).size(224, 126).alt(&video.title);
                            ui.text(&video.title)
                                .text_size(14)
                                .line_height(22)
                                .truncate();
                            ui.text(&video.meta)
                                .text_size(12)
                                .line_height(18)
                                .muted()
                                .truncate();
                        };
                        if interactive {
                            let (_, response) = card
                                .hover(|s| s.bg(theme.background.mix(theme.accent, 0.15)))
                                .children_with_response(content);
                            if response.clicked() {
                                self.selected = Some(index);
                            }
                        } else {
                            card.children(content);
                        }
                    }
                });
            });
        let actual = ui.scroll_offset(&list);
        self.actual_offset = actual;
        if let Some(y) = target {
            ui.set_scroll_offset(&list, y);
        }
        if interactive {
            for key in ['i', 'h', 'j', 'k', 'l'] {
                if ui.shortcut_pressed(Shortcut::new(key)) {
                    self.selected =
                        navigate(self.selected, key, (actual / ROW_HEIGHT) as usize * COLS);
                    if let Some(index) = self.selected {
                        ui.scroll_to_row(&list, index / COLS);
                    }
                }
            }
        }
    }
}

fn main() -> Result<(), cpui::Error> {
    let bench = std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--bench"));
    let options = Options::new("Rigili · CPUI")
        .size(1080, 680)
        .min_size(720, 360)
        .appearance(Appearance::Dark);
    cpui::run(
        options,
        Gallery {
            phase: if bench {
                Phase::Empty
            } else {
                Phase::Interactive
            },
            videos: if bench { Vec::new() } else { videos() },
            selected: None,
            probe: ScrollProbe::default(),
            actual_offset: 0.,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigation_only_moves_in_selection_mode_and_never_wraps() {
        assert_eq!(navigate(None, 'j', 0), None);
        assert_eq!(navigate(None, 'i', 12), Some(12));
        assert_eq!(navigate(Some(12), 'i', 12), None);
        assert_eq!(navigate(Some(12), 'h', 0), Some(12));
        assert_eq!(navigate(Some(14), 'l', 0), Some(14));
        assert_eq!(navigate(Some(14), 'j', 0), Some(17));
        assert_eq!(navigate(Some(17), 'k', 0), Some(14));
        assert_eq!(navigate(Some(299), 'j', 0), Some(299));
    }
}
