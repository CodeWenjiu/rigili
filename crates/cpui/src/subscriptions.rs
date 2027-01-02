use std::{collections::HashMap, sync::Arc};

use cpui::{IconName, Ui, Window};
use rigili_bilibili::{ApiError, Client, FavFolders};

use crate::{
    Action, library,
    request::{ApiAction, ensure_account},
    tooltip::Hint,
};

#[derive(Default)]
pub(crate) struct Subscriptions {
    account: Option<u64>,
    states: HashMap<u64, bool>,
    index: Index,
    change: Option<Change>,
}

#[derive(Default)]
struct Index {
    page: u32,
    last: Option<(bool, u64)>,
    complete: bool,
    failed: bool,
    loading: ApiAction<FavFolders>,
}

struct Change {
    window: Window,
    id: u64,
    add: bool,
    request: ApiAction<()>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Update {
    Added,
    Removed(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Button {
    Ready(u64, bool),
    Loading,
    Saving(bool),
    Retry,
}

impl Button {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Ready(_, true) => "已收藏",
            Self::Ready(_, false) => "收藏合集",
            Self::Loading => "加载中…",
            Self::Saving(true) => "收藏中…",
            Self::Saving(false) => "取消中…",
            Self::Retry => "重试查询",
        }
    }

    pub(crate) fn active(self) -> bool {
        matches!(self, Self::Ready(_, true) | Self::Saving(false))
    }

    pub(crate) fn busy(self) -> bool {
        matches!(self, Self::Loading | Self::Saving(_))
    }

    pub(crate) fn action(self) -> Option<Action> {
        match self {
            Self::Ready(id, subscribed) => Some(Action::SeasonFavorite(id, !subscribed)),
            Self::Retry => Some(Action::RetrySubscriptions),
            _ => None,
        }
    }

    pub(crate) fn ui(self, ui: &mut Ui<'_>) -> Option<Action> {
        let label = match self {
            Self::Ready(_, true) => "取消收藏合集",
            Self::Retry => "合集收藏状态加载失败，重试",
            _ => self.label(),
        };
        let button = ui
            .button(self.label())
            .small()
            .icon(IconName::Star)
            .aria_label(label)
            .disabled(self.busy());
        let response = if self.active() {
            button.primary()
        } else {
            button.outline()
        }
        .response()
        .hint(ui, label);
        if response.clicked() {
            self.action()
        } else {
            None
        }
    }
}

impl Subscriptions {
    #[cfg(test)]
    pub(crate) fn fixture(uid: u64, subscribed: impl IntoIterator<Item = u64>) -> Self {
        Self {
            account: Some(uid),
            states: subscribed.into_iter().map(|id| (id, true)).collect(),
            index: Index {
                complete: true,
                ..Index::default()
            },
            ..Self::default()
        }
    }

    fn sync(&mut self, account: Option<u64>) {
        if self.account != account {
            *self = Self {
                account,
                ..Self::default()
            };
        }
    }

    pub(crate) fn refresh(&mut self) {
        self.states.clear();
        self.index = Index::default();
    }

    pub(crate) fn retry(&mut self) {
        self.index.failed = false;
    }

    pub(crate) fn remember(&mut self, id: u64, subscribed: bool) {
        if self.account.is_some() && id != 0 {
            self.states.insert(id, subscribed);
        }
    }

    pub(crate) fn replace(&mut self, ids: impl Iterator<Item = u64>) {
        if self.account.is_none() {
            return;
        }
        self.states = ids.map(|id| (id, true)).collect();
        self.index = Index {
            complete: true,
            ..Default::default()
        };
    }

    pub(crate) fn cached(&self, id: u64) -> Option<Button> {
        if id == 0 {
            return None;
        }
        if let Some(change) = &self.change
            && change.id == id
        {
            return Some(Button::Saving(change.add));
        }
        if let Some(&subscribed) = self.states.get(&id) {
            return Some(Button::Ready(id, subscribed));
        }
        (self.index.complete || self.account.is_none()).then_some(Button::Ready(id, false))
    }

    pub(crate) fn button(
        &mut self,
        ui: &Ui<'_>,
        client: &Arc<Client>,
        id: u64,
        known: Option<bool>,
    ) -> Button {
        if let Some(button) = self.cached(id) {
            return button;
        }
        let Some(account) = self.account.filter(|_| id != 0) else {
            return Button::Loading;
        };
        if let Some(value) = known {
            self.remember(id, value);
            return Button::Ready(id, value);
        }
        if self.index.failed {
            return Button::Retry;
        }
        let page = self.index.page + 1;
        self.index.loading.request(ui, client, |client| async move {
            ensure_account(&client, account)?;
            client.collected_folders(account, page).await
        });
        Button::Loading
    }

    fn append(&mut self, result: Result<FavFolders, ApiError>) {
        let Ok(folders) = result else {
            self.index.failed = true;
            return;
        };
        let more = folders.has_more;
        let items = folders.into_items();
        let last = items.last().map(|f| (f.is_ugc_season(), f.id));
        if more && (last.is_none() || self.index.last == last) {
            self.index.failed = true;
            return;
        }
        for folder in items {
            if folder.is_ugc_season() && folder.is_valid() && folder.id != 0 {
                self.states.entry(folder.id).or_insert(true);
            }
        }
        self.index.page += 1;
        self.index.last = last;
        self.index.complete = !more;
    }

    pub(crate) fn set(
        &mut self,
        ui: &Ui<'_>,
        client: &Arc<Client>,
        id: u64,
        add: bool,
    ) -> Option<&'static str> {
        let Some(account) = self.account else {
            return Some("请先登录再收藏合集");
        };
        if id == 0 {
            return Some("合集信息无效");
        }
        if let Some(change) = &self.change {
            return (change.id != id).then_some("正在更新其他合集，请稍后再试");
        }
        let mut request = ApiAction::default();
        request.request(ui, client, |client| async move {
            ensure_account(&client, account)?;
            client.set_season_favorite(id, add).await
        });
        self.change = Some(Change {
            window: ui.window(),
            id,
            add,
            request,
        });
        ui.waker().wake();
        None
    }

    fn finish(&mut self) -> Option<(Window, Result<Update, &'static str>)> {
        let change = self.change.as_mut()?;
        let result = change.request.poll()?;
        let (window, id, add) = (change.window, change.id, change.add);
        self.change = None;
        let result = result
            .map(|()| {
                self.remember(id, add);
                // Changing membership shifts the page boundaries of an unfinished scan.
                if !self.index.complete {
                    self.index = Index::default();
                }
                if add {
                    Update::Added
                } else {
                    Update::Removed(id)
                }
            })
            .map_err(|error| library::failure(&error));
        Some((window, result))
    }

    pub(crate) fn poll(
        &mut self,
        ui: &Ui<'_>,
        client: &Client,
    ) -> Option<(Window, Result<Update, &'static str>)> {
        self.sync(client.account_uid().ok().filter(|&uid| uid != 0));
        if let Some(result) = self.index.loading.poll() {
            self.append(result);
            ui.waker().wake();
        }
        let outcome = self.finish()?;
        ui.waker().wake();
        Some(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    impl Subscriptions {
        pub(crate) fn respond(&mut self, id: u64, add: bool, result: Result<(), ApiError>) {
            let (send, request) = ApiAction::controlled();
            send.send(result).expect("send response");
            self.change = Some(Change {
                window: Window::MAIN,
                id,
                add,
                request,
            });
        }
    }

    #[test]
    fn membership_remains_unknown_until_all_pages_have_been_read() -> serde_json::Result<()> {
        let mut state = Subscriptions::default();
        state.sync(Some(42));
        state.append(Ok(serde_json::from_value(json!({"list":[
            {"type":11,"id":2}, {"type":21,"id":3,"state":1}, {"type":21,"id":4}
        ],"has_more":true}))?));
        assert_eq!(state.cached(2), None);
        assert_eq!(state.cached(3), None);
        assert_eq!(state.cached(4), Some(Button::Ready(4, true)));
        assert_eq!(state.index.page, 1);
        state.append(Err(ApiError::InvalidResponse("offline".into())));
        assert!(state.index.failed);
        assert_eq!(state.cached(2), None);
        state.retry();
        assert!(!state.index.failed);
        assert_eq!(state.index.page, 1);
        state.append(Ok(serde_json::from_value(
            json!({"list":[{"type":21,"id":2}]}),
        )?));
        assert_eq!(state.cached(2), Some(Button::Ready(2, true)));
        assert_eq!(state.cached(3), Some(Button::Ready(3, false)));
        assert_eq!(state.cached(0), None);
        Ok(())
    }

    #[test]
    fn pending_updates_block_duplicates_and_failed_changes_keep_membership() {
        let mut state = Subscriptions::fixture(42, [7]);
        state.respond(7, false, Err(ApiError::InvalidResponse("offline".into())));
        assert_eq!(state.cached(7), Some(Button::Saving(false)));
        assert_eq!(state.cached(7).and_then(Button::action), None);
        assert!(state.finish().expect("response").1.is_err());
        assert_eq!(state.cached(7), Some(Button::Ready(7, true)));
        state.respond(7, false, Ok(()));
        assert_eq!(state.finish(), Some((Window::MAIN, Ok(Update::Removed(7)))));
        assert_eq!(state.cached(7), Some(Button::Ready(7, false)));
        state.respond(7, true, Ok(()));
        assert_eq!(state.finish(), Some((Window::MAIN, Ok(Update::Added))));
        assert_eq!(state.cached(7), Some(Button::Ready(7, true)));
    }

    #[test]
    fn switching_accounts_discards_pending_responses_and_cached_membership() {
        let mut state = Subscriptions::fixture(42, [7]);
        state.respond(8, true, Ok(()));
        state.sync(Some(43));
        assert_eq!(state.finish(), None);
        assert_eq!(state.cached(7), None);
        assert_eq!(state.cached(8), None);
        state.sync(None);
        assert_eq!(state.cached(7), Some(Button::Ready(7, false)));
    }

    #[test]
    fn full_directory_replaces_partially_loaded_and_pending_status_queries() {
        let mut state = Subscriptions::default();
        state.sync(Some(42));
        state.remember(1, true);
        let (send, request) = ApiAction::controlled();
        state.index.loading = request;
        state.replace([7, 9].into_iter());
        assert!(send.send(Ok(FavFolders::default())).is_err());
        assert_eq!(state.cached(1), Some(Button::Ready(1, false)));
        assert_eq!(state.cached(7), Some(Button::Ready(7, true)));
        assert_eq!(state.cached(9), Some(Button::Ready(9, true)));
    }

    #[test]
    fn changing_membership_restarts_partial_scans_and_ignores_stale_pages() -> serde_json::Result<()>
    {
        let mut state = Subscriptions::default();
        state.sync(Some(42));
        let page: FavFolders = serde_json::from_value(json!({
            "list":[{"type":21,"id":7}],"has_more":true
        }))?;
        state.append(Ok(page.clone()));
        state.append(Ok(page.clone()));
        assert!(state.index.failed);
        state.respond(7, false, Ok(()));
        assert_eq!(state.finish(), Some((Window::MAIN, Ok(Update::Removed(7)))));
        assert_eq!(state.index.page, 0);
        assert!(!state.index.failed);
        state.append(Ok(page));
        assert_eq!(state.cached(7), Some(Button::Ready(7, false)));
        state.refresh();
        assert_eq!(state.cached(7), None);
        Ok(())
    }
}
