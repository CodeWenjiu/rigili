use gpui_kit::component::VirtualListScrollHandle;
use gpui_kit::*;

/// Scrolls `index` into view, preferring the shortest move that shows it fully.
///
/// Lists that move a selection from the keyboard share this behavior with the
/// card grids, whose uniform lists scroll with `ScrollStrategy::Nearest`.
pub trait RevealItem {
    fn reveal_item(&self, index: usize);
}

impl RevealItem for ListState {
    fn reveal_item(&self, index: usize) {
        let Some(item) = self.bounds_for_item(index) else {
            self.scroll_to(ListOffset {
                item_ix: index,
                offset_in_item: px(0.),
            });
            return;
        };
        let viewport = self.viewport_bounds();
        if item.top() < viewport.top() {
            self.scroll_by(item.top() - viewport.top());
        } else if item.bottom() > viewport.bottom() {
            self.scroll_by(item.bottom() - viewport.bottom());
        }
    }
}

impl RevealItem for VirtualListScrollHandle {
    fn reveal_item(&self, index: usize) {
        self.scroll_to_item(index, ScrollStrategy::Nearest);
    }
}
