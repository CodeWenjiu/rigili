use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use cpui::{IconName, Ui, Window};
use rigili_bilibili::{ApiError, Client};

use crate::Job;

const MAX_UPDATES: usize = 4;
const RETRY_DELAY: Duration = Duration::from_secs(15);
pub(crate) type Items = HashMap<String, u64>;

#[derive(Default)]
pub(crate) struct WatchLater {
    account: Option<u64>,
    items: Option<Items>,
    loading: Option<Job<Option<Items>>>,
    retry_at: Option<Instant>,
    pending: Vec<Update>,
}

struct Update {
    window: Window,
    bvid: String,
    add: bool,
    job: Job<Result<(), ApiError>>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Change {
    Added,
    Removed(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Button {
    #[default]
    Add,
    Remove,
    Loading,
    Retry,
    Adding,
    Removing,
}

impl Button {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Add => "加入稍后再看",
            Self::Remove => "从稍后再看移除",
            Self::Loading => "正在加载稍后再看…",
            Self::Retry => "稍后再看加载失败，重试",
            Self::Adding => "正在加入稍后再看…",
            Self::Removing => "正在从稍后再看移除…",
        }
    }

    pub(crate) fn icon(self) -> IconName {
        match self {
            Self::Remove | Self::Adding => IconName::Check,
            Self::Retry => IconName::Refresh,
            _ => IconName::Clock,
        }
    }

    pub(crate) fn busy(self) -> bool {
        matches!(self, Self::Loading | Self::Adding | Self::Removing)
    }
}

impl WatchLater {
    #[cfg(test)]
    pub(crate) fn fixture(uid: u64) -> Self {
        Self {
            account: Some(uid),
            items: Some(Items::new()),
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

    pub(crate) fn button(&self, bvid: &str) -> Button {
        if let Some(update) = self.pending.iter().find(|update| update.bvid == bvid) {
            return if update.add {
                Button::Adding
            } else {
                Button::Removing
            };
        }
        match &self.items {
            Some(items) if items.contains_key(bvid) => Button::Remove,
            None if self.retry_at.is_some() => Button::Retry,
            None if self.account.is_some() => Button::Loading,
            _ => Button::Add,
        }
    }

    pub(crate) fn ensure(&mut self, ui: &Ui<'_>, client: &Arc<Client>) {
        let Some(account) = self.account else { return };
        if self.items.is_some()
            || self.loading.is_some()
            || self.retry_at.is_some_and(|at| at > Instant::now())
        {
            return;
        }
        self.retry_at = None;
        let client = Arc::clone(client);
        self.loading = Some(Job::new(ui, async move {
            if client.account_uid().ok() != Some(account) {
                return None;
            }
            Some(
                client
                    .watch_later()
                    .await
                    .ok()?
                    .into_items()
                    .into_iter()
                    .filter(|item| !item.bvid.is_empty())
                    .map(|item| (item.bvid, item.aid))
                    .collect(),
            )
        }));
    }

    pub(crate) fn replace(&mut self, mut items: Items) {
        if self.account.is_none() {
            return;
        }
        if let Some(previous) = &self.items {
            for (id, aid) in &mut items {
                if *aid == 0
                    && let Some(known) = previous.get(id)
                {
                    *aid = *known;
                }
            }
        }
        self.loading = None;
        self.retry_at = None;
        self.items = Some(items);
    }

    pub(crate) fn toggle(
        &mut self,
        ui: &Ui<'_>,
        client: &Arc<Client>,
        bvid: String,
    ) -> Option<&'static str> {
        let Some(account) = self.account else {
            return Some("请先登录");
        };
        let add = match self.button(&bvid) {
            Button::Add => true,
            Button::Remove => false,
            Button::Retry => {
                self.retry_at = None;
                self.ensure(ui, client);
                return None;
            }
            _ => return None,
        };
        if self.pending.len() >= MAX_UPDATES {
            return Some("正在处理其他视频，请稍后再试");
        }
        let aid = self
            .items
            .as_ref()
            .and_then(|items| items.get(&bvid))
            .copied()
            .unwrap_or_default();
        let client = Arc::clone(client);
        let id = bvid.clone();
        let job = Job::new(ui, async move {
            if client.account_uid()? != account {
                return Err(ApiError::InvalidResponse("登录状态已改变".into()));
            }
            if add {
                return client.watch_later_add(&id).await;
            }
            let aid = if aid == 0 {
                let Some(row) = client
                    .watch_later()
                    .await?
                    .into_items()
                    .into_iter()
                    .find(|row| row.bvid == id)
                else {
                    return Ok(());
                };
                row.aid
            } else {
                aid
            };
            if aid == 0 || client.account_uid()? != account {
                return Err(ApiError::InvalidResponse("稍后再看状态已改变".into()));
            }
            client.watch_later_remove(aid).await
        });
        self.pending.push(Update {
            window: ui.window(),
            bvid,
            add,
            job,
        });
        None
    }

    fn finish(
        &mut self,
        bvid: String,
        add: bool,
        result: Result<(), ApiError>,
    ) -> Result<Change, &'static str> {
        if let Err(error) = result {
            return Err(if error.is_login_required() {
                "请重新登录"
            } else if add {
                "加入稍后再看失败，请稍后重试"
            } else {
                "移出稍后再看失败，请稍后重试"
            });
        }
        let items = self.items.as_mut().ok_or("登录状态已改变")?;
        if add {
            items.entry(bvid).or_default();
            Ok(Change::Added)
        } else {
            items.remove(&bvid);
            Ok(Change::Removed(bvid))
        }
    }

    pub(crate) fn poll(
        &mut self,
        ui: &Ui<'_>,
        client: &Client,
    ) -> Option<(Window, Result<Change, &'static str>)> {
        self.sync(client.account_uid().ok().filter(|id| *id != 0));
        if let Some(items) = self.loading.as_mut().and_then(Job::poll) {
            self.loading = None;
            self.items = items;
            if self.items.is_none() {
                self.retry_at = Some(Instant::now() + RETRY_DELAY);
            }
            ui.waker().wake();
        }
        let (index, result) = self
            .pending
            .iter_mut()
            .enumerate()
            .find_map(|(i, update)| update.job.poll().map(|result| (i, result)))?;
        let update = self.pending.swap_remove(index);
        let result = self.finish(update.bvid, update.add, result);
        ui.waker().wake();
        Some((update.window, result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_updates_leave_the_last_known_membership_intact() {
        let mut later = WatchLater::default();
        later.sync(Some(1));
        later.replace(Items::from([("BV1".into(), 42)]));
        for (id, add, button) in [("BV1", false, Button::Remove), ("BV2", true, Button::Add)] {
            let error = ApiError::InvalidResponse("private detail".into());
            assert!(
                later
                    .finish(id.into(), add, Err(error))
                    .is_err_and(|message| !message.contains("private"))
            );
            assert_eq!(later.button(id), button);
        }
    }

    #[test]
    fn membership_follows_changes_refresh_and_account_switches() {
        let mut later = WatchLater::default();
        assert_eq!(later.button("BV1"), Button::Add);
        later.sync(Some(1));
        assert_eq!(later.button("BV1"), Button::Loading);
        later.replace(Items::from([("BV1".into(), 42)]));
        assert_eq!(later.finish("BV2".into(), true, Ok(())), Ok(Change::Added));
        assert_eq!(later.button("BV2"), Button::Remove);
        later.replace(Items::from([("BV1".into(), 0), ("BV3".into(), 67)]));
        assert_eq!(
            later.items.as_ref().and_then(|items| items.get("BV3")),
            Some(&67)
        );
        assert_eq!(
            later.items.as_ref().and_then(|items| items.get("BV1")),
            Some(&42)
        );
        assert_eq!(later.button("BV2"), Button::Add);
        assert_eq!(later.button("BV3"), Button::Remove);
        assert_eq!(
            later.finish("BV1".into(), false, Ok(())),
            Ok(Change::Removed("BV1".into()))
        );
        assert_eq!(later.button("BV1"), Button::Add);
        later.sync(Some(2));
        assert_eq!(later.button("BV3"), Button::Loading);
        later.sync(None);
        assert_eq!(later.button("BV3"), Button::Add);
    }
}
