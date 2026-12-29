use cpui::{Key, Response, Shortcut, Ui};

cpui::actions! {
    enum Command {
        Back = "back",
    }
}

pub(crate) fn begin(ui: &mut Ui<'_>) {
    if ui.key_for(Command::Back).is_none() {
        ui.set_keymap(ui.keymap().clone().bind("b", Command::Back));
    }
    // CPUI 把弹层的 Escape 标为已认领，输入框的 Escape 则留给编辑器。
    if ui.input().keys.contains(&Key::Escape) && !ui.key_pressed(Key::Escape) {
        ui.take_key(Key::Escape);
    }
}

pub(crate) fn pressed(ui: &Ui<'_>) -> bool {
    ui.back_pressed() || (ui.input().preedit.is_empty() && ui.shortcut_pressed(Shortcut::new('b')))
}

pub(crate) fn page(ui: &Ui<'_>) -> bool {
    if ui.key_for(Command::Back).is_none() {
        return pressed(ui);
    }
    ui.back_pressed() || (ui.input().preedit.is_empty() && ui.action(Command::Back))
}

pub(crate) fn dialog(ui: &mut Ui<'_>, key: impl std::hash::Hash) -> bool {
    if !ui.is_dialog_open(&key) {
        return false;
    }
    ui.take_key(Key::Escape);
    if !pressed(ui) {
        return false;
    }
    ui.close_dialog(key);
    true
}

pub(crate) fn popup<'a, R>(
    ui: &mut Ui<'a>,
    show: impl FnOnce(&mut Ui<'a>) -> Option<R>,
) -> Option<R> {
    // CPUI 回收本轮未声明的菜单，页面快捷键沿用上一轮的禁用状态。
    if pressed(ui) {
        return None;
    }
    let open = show(ui);
    if open.is_some() {
        ui.set_action_enabled(Command::Back, false);
    }
    open
}

pub(crate) fn context_menu<'a, R>(
    ui: &mut Ui<'a>,
    target: &Response,
    body: impl FnOnce(&mut Ui<'a>) -> R,
) -> Option<R> {
    popup(ui, |ui| ui.context_menu(target).children(body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct View {
        backs: usize,
        draft: String,
        choice: usize,
    }

    impl cpui::App for View {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            begin(ui);
            self.backs += usize::from(page(ui));
            let trigger = ui.button("卡片").response();
            context_menu(ui, &trigger, |ui| {
                ui.menu_item("在新标签页打开");
            });
            let choices = &[(0, "甲"), (1, "乙")];
            if let Some(next) = crate::navigation::choice_menu(ui, "分类", choices, &self.choice)
            {
                self.choice = next;
            }
            ui.text_input(&mut self.draft).aria_label("编辑");
        }
    }

    #[test]
    fn back_dismisses_menus_without_navigating_or_changing_a_choice() -> anyhow::Result<()> {
        let mut view = View::default();
        let mut ctx = cpui::Context::new(cpui::Theme {
            motion: 0.,
            ..crate::theme()
        });
        let mut screen = cpui::Offscreen::new(480., 360., 1.)?;
        ctx.frame(&mut screen, &mut view);
        for item in ["在新标签页打开", "乙"] {
            if item == "乙" {
                crate::tests::click_label(&mut ctx, &mut screen, &mut view, "分类")?;
            } else {
                let button = ctx
                    .accessibility()
                    .nodes
                    .into_iter()
                    .find(|(_, n)| n.label() == Some("卡片"))
                    .and_then(|(_, n)| n.bounds())
                    .ok_or_else(|| anyhow::anyhow!("卡片"))?;
                ctx.input.pointer = Some(((button.x0 + 4.) as f32, (button.y0 + 4.) as f32));
                ctx.input.secondary = true;
                ctx.frame(&mut screen, &mut view);
            }
            let visible = |ctx: &cpui::Context| {
                ctx.accessibility()
                    .nodes
                    .iter()
                    .any(|(_, n)| n.label() == Some(item))
            };
            assert!(visible(&ctx), "{item}");
            ctx.input.push_shortcut(Shortcut::new(Key::Escape));
            ctx.frame(&mut screen, &mut view);
            assert!(visible(&ctx), "{item}");
            ctx.input.push_shortcut(Shortcut::new('b'));
            ctx.frame(&mut screen, &mut view);
            ctx.frame(&mut screen, &mut view);
            assert!(!visible(&ctx), "{item}");
            assert_eq!(view.backs, 0);
            assert_eq!(view.choice, 0);
        }
        crate::tests::click_label(&mut ctx, &mut screen, &mut view, "分类")?;
        crate::tests::click_label(&mut ctx, &mut screen, &mut view, "乙")?;
        assert_eq!(view.choice, 1);
        Ok(())
    }

    #[test]
    fn typing_and_composing_do_not_navigate() -> anyhow::Result<()> {
        let mut view = View::default();
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(480., 360., 1.)?;
        crate::tests::click_label(&mut ctx, &mut screen, &mut view, "编辑")?;
        ctx.input.push_shortcut(Shortcut::new('b'));
        ctx.input.text = "b".into();
        ctx.frame(&mut screen, &mut view);
        assert_eq!(view.draft, "b");
        assert_eq!(view.backs, 0);
        ctx.input.push_shortcut(Shortcut::new(Key::Escape));
        ctx.frame(&mut screen, &mut view);
        ctx.input.preedit = "bei".into();
        ctx.input.push_shortcut(Shortcut::new('b'));
        ctx.frame(&mut screen, &mut view);
        assert_eq!(view.backs, 0);
        ctx.input.preedit.clear();
        ctx.input.push_shortcut(Shortcut::new('b'));
        ctx.frame(&mut screen, &mut view);
        assert_eq!(view.backs, 1);
        Ok(())
    }
}
