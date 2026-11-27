use gpui_kit::component::VirtualListScrollHandle;
use gpui_kit::*;

/// Scrolls `index` into view, preferring the shortest move that shows it fully.
///
/// Lists that move a selection from the keyboard share this behavior with the
/// card grids, whose uniform lists scroll with `ScrollStrategy::Nearest`.
pub trait RevealItem {
    fn reveal_item(&self, index: usize);
}

impl RevealItem for VirtualListScrollHandle {
    fn reveal_item(&self, index: usize) {
        self.scroll_to_item(index, ScrollStrategy::Nearest);
    }
}

/// Where a row of a `ListState` list is drawn, in window coordinates.
///
/// The list lays its rows out below its top padding, but reports their bounds
/// from its own top edge, so the padding the list is drawn with is part of the
/// conversion.
fn list_item_bounds(
    list: &ListState,
    index: usize,
    padding: Edges<Pixels>,
) -> Option<Bounds<Pixels>> {
    let row = list.bounds_for_item(index)?;
    Some(Bounds::new(
        row.origin + point(px(0.), padding.top),
        row.size,
    ))
}

/// Whether the row is drawn fully inside the list's content area.
pub fn list_item_is_visible(
    list: &ListState,
    index: usize,
    padding: Edges<Pixels>,
) -> Option<bool> {
    let row = list_item_bounds(list, index, padding)?;
    let viewport = list.viewport_bounds();
    Some(
        row.top() >= viewport.top() + padding.top
            && row.bottom() <= viewport.bottom() - padding.bottom,
    )
}

/// Scrolls the row into view, preferring the shortest move that shows it fully
/// and keeping the list's own padding clear.
pub fn reveal_list_item(list: &ListState, index: usize, padding: Edges<Pixels>) {
    let Some(row) = list_item_bounds(list, index, padding) else {
        list.scroll_to(ListOffset {
            item_ix: index,
            offset_in_item: px(0.),
        });
        return;
    };
    let viewport = list.viewport_bounds();
    if row.top() < viewport.top() + padding.top {
        list.scroll_by(row.top() - (viewport.top() + padding.top));
    } else if row.bottom() > viewport.bottom() - padding.bottom {
        list.scroll_by(row.bottom() - (viewport.bottom() - padding.bottom));
    }
}
