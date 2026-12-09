use gpui_kit::*;

use rigili_core::{FocusMain, OpenSearch, OpenSpace};
use rigili_playback::{PlaybackRequest, PlaylistAdd, PlayerWindow};

use super::MainView;

pub(super) struct Playback {
    handle: AnyWindowHandle,
    view: Entity<PlayerWindow>,
    _space_sub: Subscription,
    _search_sub: Subscription,
    _focus_sub: Subscription,
}

impl Playback {
    pub(super) fn open(
        request: PlaybackRequest,
        main_window: AnyWindowHandle,
        main: WeakEntity<MainView>,
        cx: &mut App,
    ) -> Result<Self> {
        let (handle, view) = rigili_playback::open(request, cx)?;
        let space_main = main.clone();
        let space_sub = cx.subscribe(&view, move |_, event: &OpenSpace, cx| {
            let request = event.clone();
            let main = space_main.clone();
            let _ = main_window.update(cx, |_, window, cx| {
                if let Some(main) = main.upgrade() {
                    main.update(cx, |main, cx| main.open_space(request, window, cx));
                }
                window.activate_window();
            });
        });
        let search_sub = cx.subscribe(&view, move |_, event: &OpenSearch, cx| {
            let keyword = event.keyword.clone();
            let main = main.clone();
            let _ = main_window.update(cx, |_, window, cx| {
                if let Some(main) = main.upgrade() {
                    main.update(cx, |main, cx| main.open_search(keyword, window, cx));
                }
                window.activate_window();
            });
        });
        let focus_sub = cx.subscribe(&view, move |_, _: &FocusMain, cx| {
            let _ = main_window.update(cx, |_, window, _| window.activate_window());
        });
        Ok(Self {
            handle,
            view,
            _space_sub: space_sub,
            _search_sub: search_sub,
            _focus_sub: focus_sub,
        })
    }

    pub(super) fn load(&self, request: PlaybackRequest, new_tab: bool, cx: &mut App) -> Result<()> {
        let view = self.view.clone();
        self.handle.update(cx, |_, window, cx| {
            view.update(cx, |player_window, cx| {
                player_window.play(request, new_tab, window, cx)
            });
            window.activate_window();
        })
    }

    pub(super) fn add_to_playlist(
        &self,
        request: PlaybackRequest,
        author: String,
        duration: String,
        cx: &mut App,
    ) -> PlaylistAdd {
        let view = self.view.clone();
        let mut outcome = PlaylistAdd::Unavailable;
        let _ = self.handle.update(cx, |_, _, cx| {
            view.update(cx, |player_window, cx| {
                outcome = player_window.add_to_playlist(request, author, duration, cx);
            });
        });
        outcome
    }

    pub(super) fn activate(&self, cx: &mut App) {
        let _ = self
            .handle
            .update(cx, |_, window, _| window.activate_window());
    }

    pub(super) fn is_for(&self, window_id: WindowId) -> bool {
        self.handle.window_id() == window_id
    }
}
