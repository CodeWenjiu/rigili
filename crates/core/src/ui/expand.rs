use gpui_kit::assets::IconName;
use gpui_kit::component::button::*;
use gpui_kit::component::*;
use gpui_kit::prelude::*;
use gpui_kit::*;

/// The inline "展开 / 收起" affordance shared by the description and comments.
pub fn toggle(
    id: impl Into<ElementId>,
    expanded: bool,
    action: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    Button::new(id)
        .link()
        .xsmall()
        .role(Role::Button)
        .text_decoration_none()
        .label(if expanded { "收起" } else { "展开" })
        .child(
            Icon::new(if expanded {
                IconName::ChevronUp
            } else {
                IconName::ChevronDown
            })
            .size(px(12.)),
        )
        .on_click(move |_, window, cx| action(window, cx))
        .into_any_element()
}
