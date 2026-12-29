use std::{fmt::Display, time::Duration};

use cpui::{Button, Element, IconName, Response, Theme, Ui};

const DELAY: Duration = Duration::from_millis(500);

pub(crate) trait Hint {
    fn hint(self, ui: &mut Ui<'_>, text: impl Display) -> Self;
    fn hint_for(self, ui: &mut Ui<'_>, parent: &Response, text: impl Display);
}

impl Hint for Response {
    fn hint(self, ui: &mut Ui<'_>, text: impl Display) -> Self {
        ui.tooltip_with(&self, text).delay(DELAY);
        self
    }

    fn hint_for(self, ui: &mut Ui<'_>, parent: &Response, text: impl Display) {
        ui.tooltip_with(&self, text)
            .focus_trigger(parent)
            .delay(DELAY);
    }
}

pub(crate) fn icon(ui: &mut Ui<'_>, label: &str, name: IconName) -> Response {
    button(ui, label, name, |b| b.response()).hint(ui, label)
}

pub(crate) fn button(
    ui: &mut Ui<'_>,
    label: impl Display,
    name: IconName,
    show: impl FnOnce(Element<'_, '_, Button>) -> Response,
) -> Response {
    // CPUI 的 icon_only 强制绑定默认延时的提示。空标签按钮用零间距让图标居中。
    let theme = ui.theme();
    ui.with_theme(
        Theme {
            spacing: 0.,
            ..theme
        },
        |ui| {
            show(
                ui.button("")
                    .icon(name)
                    .ghost()
                    .w(theme.control_height)
                    .aria_label(label),
            )
        },
    )
}

pub(crate) fn small_button(
    ui: &mut Ui<'_>,
    label: impl Display,
    name: IconName,
    show: impl FnOnce(Element<'_, '_, Button>) -> Response,
) -> Response {
    let size = ui.theme().control_height_sm;
    button(ui, label, name, |b| show(b.small().w(size)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[derive(Default)]
    struct Toolbar {
        points: [(f32, f32); 3],
        opened: bool,
    }

    impl cpui::App for Toolbar {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            ui.row().items_center().gap(8).children(|ui| {
                let first = icon(ui, "刷新", IconName::Refresh);
                let second = ui.button("返回").response().hint(ui, "返回  B");
                let (title, row) = ui.row().w(80).children_with_response(|ui| {
                    ui.text("完整的视频标题").w_fill().truncate().response()
                });
                title.hint_for(ui, &row, "完整的视频标题");
                self.opened |= row.clicked();
                self.points = [first, second, title].map(|r| {
                    let rect = r.rect();
                    (rect.x + rect.w / 2., rect.y + rect.h / 2.)
                });
            });
        }
    }

    #[test]
    fn keyboard_focus_shows_the_hint_immediately() -> anyhow::Result<()> {
        let mut app = Toolbar::default();
        let mut ctx = cpui::Context::new(Theme {
            motion: 0.,
            ..crate::theme()
        });
        let mut screen = cpui::Offscreen::new(360., 160., 1.)?;
        ctx.frame(&mut screen, &mut app);
        ctx.input.push_shortcut(cpui::Shortcut::new(cpui::Key::Tab));
        ctx.frame(&mut screen, &mut app);
        assert!(
            ctx.accessibility()
                .nodes
                .iter()
                .any(|(_, n)| n.role() == cpui::accesskit::Role::Tooltip)
        );
        Ok(())
    }

    #[test]
    fn each_hover_requires_a_full_dwell_even_after_another_hint() -> anyhow::Result<()> {
        let mut app = Toolbar::default();
        let mut ctx = cpui::Context::new(Theme {
            motion: 0.,
            ..crate::theme()
        });
        let mut screen = cpui::Offscreen::new(360., 160., 1.)?;
        let start = Instant::now();
        for _ in 0..2 {
            ctx.input.time = Some(start);
            ctx.frame(&mut screen, &mut app);
        }
        let [icon, button, title] = app.points;
        for (ms, pointer, visible) in [
            (10, Some(icon), false),
            (509, Some(icon), false),
            (510, Some(icon), true),
            (520, Some(button), false),
            (850, None, false),
            (900, Some(button), false),
            (1399, Some(button), false),
            (1400, Some(button), true),
            (1410, Some(title), false),
            (1909, Some(title), false),
            (1910, Some(title), true),
        ] {
            ctx.input.pointer = pointer;
            ctx.input.time = Some(start + Duration::from_millis(ms));
            ctx.frame(&mut screen, &mut app);
            let shown = ctx
                .accessibility()
                .nodes
                .iter()
                .any(|(_, n)| n.role() == cpui::accesskit::Role::Tooltip);
            assert_eq!(shown, visible, "at {ms} ms");
        }
        crate::tests::click_label(&mut ctx, &mut screen, &mut app, "完整的视频标题")?;
        assert!(app.opened);
        Ok(())
    }
}
