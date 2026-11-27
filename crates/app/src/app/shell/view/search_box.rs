rigili_macro::mod_prv!(panel);

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::*;
use rigili_bilibili::{HotWord, SearchSuggestion};

use super::MainView;
use crate::app::preferences;
use rigili_core::client;
use rigili_core::runtime::spawn_api;

const HISTORY_COLLAPSED: usize = 10;
const SUGGESTION_LIMIT: usize = 10;
const SUGGESTION_DEBOUNCE: Duration = Duration::from_millis(160);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SearchMotion {
    Up,
    Down,
    Left,
    Right,
}

pub(super) struct SearchBox {
    input: Entity<InputState>,
    _input_sub: Subscription,
    open: bool,
    suppress_change: bool,
    history_expanded: bool,
    hot: Vec<HotWord>,
    hot_loading: bool,
    hot_loaded: bool,
    suggestions: Vec<SearchSuggestion>,
    active_suggestion: Option<usize>,
    history_selection: Option<usize>,
    history_bounds: Rc<RefCell<Vec<Bounds<Pixels>>>>,
    panel_scroll: ScrollHandle,
    suggestion_generation: u64,
}

impl SearchBox {
    pub(super) fn new(window: &mut Window, cx: &mut Context<MainView>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("搜索视频、番剧、用户"));
        let input_sub = cx.subscribe_in(&input, window, |this, _, event, window, cx| {
            this.handle_search_input(event, window, cx);
        });
        Self {
            input,
            _input_sub: input_sub,
            open: false,
            suppress_change: false,
            history_expanded: false,
            hot: Vec::new(),
            hot_loading: false,
            hot_loaded: false,
            suggestions: Vec::new(),
            active_suggestion: None,
            history_selection: None,
            history_bounds: Rc::new(RefCell::new(Vec::new())),
            panel_scroll: ScrollHandle::new(),
            suggestion_generation: 0,
        }
    }

    pub(super) fn input(&self) -> &Entity<InputState> {
        &self.input
    }

    pub(super) fn value(&self, cx: &App) -> String {
        self.input.read(cx).value().to_string()
    }

    pub(super) fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.read(cx).focus_handle(cx)
    }

    pub(super) fn set_value(&self, value: String, window: &mut Window, cx: &mut App) {
        self.input
            .update(cx, |input, cx| input.set_value(value, window, cx));
    }

    pub(super) fn focus(&self, window: &mut Window, cx: &mut App) {
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }

    pub(super) fn close(&mut self) {
        self.open = false;
        self.active_suggestion = None;
        self.history_selection = None;
    }
}

impl MainView {
    pub(super) fn handle_search_input(
        &mut self,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::PressEnter { .. } => self.submit_search(window, cx),
            InputEvent::Focus => self.open_search_box(cx),
            InputEvent::Blur => {}
            InputEvent::Change => self.search_changed(cx),
        }
    }

    pub(super) fn open_search_box(&mut self, cx: &mut Context<Self>) {
        if self.search_box.open {
            return;
        }
        self.search_box.open = true;
        self.search_box.history_selection = None;
        self.load_hot_words(cx);
        self.refresh_suggestions(cx);
        cx.notify();
    }

    pub(super) fn dismiss_search_box(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let focused = self.search_box.focus_handle(cx).is_focused(window);
        self.search_box.close();
        if focused {
            self.blur_search(window, cx);
        }
        cx.notify();
    }

    pub(super) fn search_box_is_open(&self) -> bool {
        self.search_box.open
    }

    pub(super) fn move_suggestion_selection(&mut self, down: bool, cx: &mut Context<Self>) -> bool {
        if !self.search_box.open || self.search_box.suggestions.is_empty() {
            return false;
        }
        let next = next_selection(
            self.search_box.active_suggestion,
            self.search_box.suggestions.len(),
            down,
        );
        if next != self.search_box.active_suggestion {
            self.search_box.active_suggestion = next;
            cx.notify();
        }
        true
    }

    pub(super) fn move_search_selection(
        &mut self,
        motion: SearchMotion,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.search_box.open {
            return false;
        }
        if !self.search_box.value(cx).trim().is_empty() {
            return self.move_suggestion_selection(matches!(motion, SearchMotion::Down), cx);
        }

        let count = self.visible_history(cx).len();
        if count == 0 {
            let handled = self.search_box.history_selection.take().is_some();
            if handled {
                cx.notify();
            }
            return handled;
        }

        let current = self
            .search_box
            .history_selection
            .filter(|&index| index < count);
        let bounds = self.search_box.history_bounds.borrow();
        let bounds_ready = bounds.len() == count;
        let next = match (current, motion) {
            (None, SearchMotion::Down) => Some(0),
            (None, _) => None,
            (Some(index), SearchMotion::Left) => Some(index.saturating_sub(1)),
            (Some(index), SearchMotion::Right) => Some((index + 1).min(count - 1)),
            (Some(index), SearchMotion::Down) if bounds_ready => {
                vertical_target(&bounds, index, true).or(Some(index))
            }
            (Some(index), SearchMotion::Down) => Some((index + 1).min(count - 1)),
            (Some(index), SearchMotion::Up) if bounds_ready => {
                vertical_target(&bounds, index, false)
            }
            (Some(index), SearchMotion::Up) => index.checked_sub(1),
        };
        drop(bounds);

        let handled = current.is_some() || next.is_some();
        if next != current {
            self.search_box.history_selection = next;
            if let Some(index) = next {
                self.reveal_history(index);
            }
            cx.notify();
        }
        handled
    }

    pub(super) fn pick_search_selection(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.search_box.value(cx).trim().is_empty() {
            self.search_box.history_selection = None;
            return self.pick_active_suggestion(window, cx);
        }
        let Some(index) = self.search_box.history_selection else {
            return false;
        };
        let keyword = self.visible_history(cx).get(index).cloned();
        let Some(keyword) = keyword else {
            self.search_box.history_selection = None;
            cx.notify();
            return false;
        };
        self.pick_search(keyword, window, cx);
        true
    }

    pub(super) fn clear_history_selection(&mut self, cx: &mut Context<Self>) -> bool {
        if self.search_box.history_selection.take().is_none() {
            return false;
        }
        cx.notify();
        true
    }

    pub(super) fn history_selection_active(&self) -> bool {
        self.search_box.history_selection.is_some()
    }

    pub(super) fn visible_history<'a>(&self, cx: &'a App) -> &'a [String] {
        let history = preferences::search_history(cx);
        let visible = if self.search_box.history_expanded {
            history.len()
        } else {
            history.len().min(HISTORY_COLLAPSED)
        };
        &history[..visible]
    }

    fn reveal_history(&self, index: usize) {
        let bounds = self.search_box.history_bounds.borrow();
        let Some(chip) = bounds.get(index) else {
            return;
        };
        let viewport = self.search_box.panel_scroll.bounds();
        if viewport.size.height <= px(0.) {
            return;
        }
        let offset = self.search_box.panel_scroll.offset();
        let mut next = offset;
        if chip.top() < viewport.top() {
            next.y = offset.y + (viewport.top() - chip.top());
        } else if chip.bottom() > viewport.bottom() {
            next.y = offset.y - (chip.bottom() - viewport.bottom());
        }
        if next != offset {
            next.y = next.y.clamp(self.search_box.panel_scroll.max_offset().y, px(0.));
            self.search_box.panel_scroll.set_offset(next);
        }
    }

    pub(super) fn pick_active_suggestion(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(index) = self.search_box.active_suggestion else {
            return false;
        };
        let Some(suggestion) = self.search_box.suggestions.get(index).cloned() else {
            return false;
        };
        self.pick_search(suggestion.value, window, cx);
        true
    }

    fn search_changed(&mut self, cx: &mut Context<Self>) {
        if self.search_box.suppress_change {
            return;
        }
        self.search_box.history_selection = None;
        if !self.search_box.open {
            self.search_box.open = true;
            self.load_hot_words(cx);
        }
        self.refresh_suggestions(cx);
        cx.notify();
    }

    fn refresh_suggestions(&mut self, cx: &mut Context<Self>) {
        self.search_box.active_suggestion = None;
        let term = self.search_box.value(cx).trim().to_owned();
        if term.is_empty() {
            self.search_box.suggestion_generation += 1;
            self.search_box.suggestions.clear();
            return;
        }
        self.request_suggestions(term, cx);
    }

    fn request_suggestions(&mut self, term: String, cx: &mut Context<Self>) {
        let Ok(client) = client::get(cx) else {
            return;
        };
        self.search_box.suggestion_generation += 1;
        let generation = self.search_box.suggestion_generation;

        spawn_api(
            cx,
            async move {
                tokio::time::sleep(SUGGESTION_DEBOUNCE).await;
                client.search_suggestions(&term).await
            },
            move |this, result, cx| {
                if this.search_box.suggestion_generation != generation {
                    return;
                }
                match result {
                    Ok(mut suggestions) => {
                        suggestions.items.truncate(SUGGESTION_LIMIT);
                        this.search_box.suggestions = suggestions.items;
                    }
                    Err(_) => this.search_box.suggestions.clear(),
                }
                this.search_box.active_suggestion = None;
                cx.notify();
            },
        );
    }

    fn load_hot_words(&mut self, cx: &mut Context<Self>) {
        if self.search_box.hot_loading || self.search_box.hot_loaded {
            return;
        }
        let Ok(client) = client::get(cx) else {
            return;
        };
        self.search_box.hot_loading = true;
        cx.notify();

        spawn_api(
            cx,
            async move { client.hot_words().await },
            move |this, result, cx| {
                this.search_box.hot_loading = false;
                if let Ok(hot) = result {
                    this.search_box.hot = hot.items;
                    this.search_box.hot_loaded = true;
                }
                cx.notify();
            },
        );
    }

    pub(super) fn pick_search(
        &mut self,
        keyword: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.search_box.suppress_change = true;
        self.search_box.set_value(keyword, window, cx);
        self.search_box.suppress_change = false;
        self.search_box.open = false;
        self.submit_search(window, cx);
        cx.notify();
    }
}

fn next_selection(current: Option<usize>, count: usize, down: bool) -> Option<usize> {
    if count == 0 {
        return None;
    }
    Some(if down {
        current.map_or(0, |index| (index + 1).min(count - 1))
    } else {
        current.map_or(count - 1, |index| index.saturating_sub(1))
    })
}

fn vertical_target(bounds: &[Bounds<Pixels>], current: usize, down: bool) -> Option<usize> {
    let origin = bounds.get(current)?;
    let origin_top = origin.top().as_f32();
    let origin_bottom = origin.bottom().as_f32();
    let origin_center = (origin.left().as_f32() + origin.right().as_f32()) / 2.;

    let mut best: Option<(usize, f32, f32)> = None;
    for (index, bounds) in bounds.iter().enumerate() {
        if index == current {
            continue;
        }
        let top = bounds.top().as_f32();
        let bottom = bounds.bottom().as_f32();
        let ahead = if down {
            top > origin_bottom - 1.
        } else {
            bottom < origin_top + 1.
        };
        if !ahead {
            continue;
        }
        let dy = if down {
            top - origin_bottom
        } else {
            origin_top - bottom
        };
        let center = (bounds.left().as_f32() + bounds.right().as_f32()) / 2.;
        let dx = (center - origin_center).abs();
        if best.is_none_or(|(_, best_dy, best_dx)| (dy, dx) < (best_dy, best_dx)) {
            best = Some((index, dy, dx));
        }
    }
    best.map(|(index, _, _)| index)
}

#[cfg(test)]
mod tests {
    use gpui_kit::{Bounds, Pixels, point, px, size};

    use super::{next_selection, vertical_target};

    fn bound(x: f32, y: f32, width: f32, height: f32) -> Bounds<Pixels> {
        Bounds {
            origin: point(px(x), px(y)),
            size: size(px(width), px(height)),
        }
    }

    #[test]
    fn selects_and_clamps_suggestions() {
        assert_eq!(next_selection(None, 3, true), Some(0));
        assert_eq!(next_selection(None, 3, false), Some(2));
        assert_eq!(next_selection(None, 0, true), None);
        assert_eq!(next_selection(Some(0), 0, false), None);
        assert_eq!(next_selection(Some(0), 3, true), Some(1));
        assert_eq!(next_selection(Some(2), 3, true), Some(2));
        assert_eq!(next_selection(Some(0), 3, false), Some(0));
        assert_eq!(next_selection(Some(2), 3, false), Some(1));
    }

    #[test]
    fn vertical_moves_pick_the_nearest_chip_in_the_target_row() {
        let bounds = vec![
            bound(0., 0., 80., 30.),
            bound(90., 0., 100., 30.),
            bound(200., 0., 60., 30.),
            bound(0., 38., 70., 30.),
            bound(90., 38., 110., 30.),
        ];

        assert_eq!(vertical_target(&bounds, 0, true), Some(3));
        assert_eq!(vertical_target(&bounds, 2, true), Some(4));
        assert_eq!(vertical_target(&bounds, 3, false), Some(0));
        assert_eq!(vertical_target(&bounds, 4, false), Some(1));
        assert_eq!(vertical_target(&bounds, 3, true), None);
        assert_eq!(vertical_target(&bounds, 0, false), None);
    }
}
