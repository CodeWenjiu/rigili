use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    task::{Context, Poll, Wake, Waker},
};

use cpui::Ui;
use rigili_bilibili::{ApiError, Client};
use tokio::task::{JoinError, JoinHandle};

pub(crate) fn ensure_account(client: &Client, account: u64) -> Result<(), ApiError> {
    if client.account_uid()? != account {
        return Err(ApiError::InvalidResponse("登录状态已改变".into()));
    }
    Ok(())
}

struct Redraw {
    ui: cpui::Waker,
    notified: AtomicBool,
}

impl Redraw {
    fn poll<T>(self: &Arc<Self>, task: &mut JoinHandle<T>) -> Poll<Result<T, JoinError>> {
        let waker = Waker::from(self.clone());
        Pin::new(task).poll(&mut Context::from_waker(&waker))
    }
}

impl Wake for Redraw {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if !self.notified.swap(true, Ordering::Release) {
            self.ui.wake();
        }
    }
}

pub(crate) struct Job<T>(Task<T>);

enum Task<T> {
    Running(JoinHandle<T>, Arc<Redraw>),
    Finished(Option<Box<Result<T, JoinError>>>),
    #[cfg(test)]
    Controlled(std::sync::mpsc::Receiver<T>),
}

impl<T: Send + 'static> Job<T> {
    pub(crate) fn new(ui: &Ui<'_>, future: impl Future<Output = T> + Send + 'static) -> Self {
        Self::spawn(ui.waker(), future)
    }

    fn spawn(redraw: cpui::Waker, future: impl Future<Output = T> + Send + 'static) -> Self {
        let waker = Arc::new(Redraw {
            ui: redraw,
            notified: AtomicBool::new(false),
        });
        let mut task = tokio::spawn(future);
        // Register before returning: an idle window may not draw another frame.
        match waker.poll(&mut task) {
            Poll::Pending => Self(Task::Running(task, waker)),
            Poll::Ready(result) => {
                waker.wake();
                Self(Task::Finished(Some(Box::new(result))))
            }
        }
    }

    #[cfg(test)]
    pub(crate) async fn wait(&mut self) {
        if let Task::Running(task, _) = &mut self.0 {
            self.0 = Task::Finished(Some(Box::new(task.await)));
        }
    }

    #[cfg(test)]
    pub(crate) fn controlled() -> (std::sync::mpsc::Sender<T>, Self) {
        let (sender, receiver) = std::sync::mpsc::channel();
        (sender, Self(Task::Controlled(receiver)))
    }

    #[cfg(test)]
    pub(crate) fn pending() -> Self {
        Self::spawn(cpui::Waker::new(|| {}), std::future::pending())
    }
}

impl<T: Interrupted> Job<T> {
    pub(crate) fn poll(&mut self) -> Option<T> {
        let value = match &mut self.0 {
            Task::Running(task, waker) => {
                if !waker.notified.load(Ordering::Acquire) {
                    return None;
                }
                waker.notified.store(false, Ordering::Relaxed);
                let Poll::Ready(result) = waker.poll(task) else {
                    return None;
                };
                self.0 = Task::Finished(None);
                result
            }
            Task::Finished(result) => *result.take()?,
            #[cfg(test)]
            Task::Controlled(receiver) => Ok(receiver.try_recv().ok()?),
        };
        Some(value.unwrap_or_else(|_| T::interrupted()))
    }
}

impl<T> Drop for Job<T> {
    fn drop(&mut self) {
        if let Task::Running(task, _) = &self.0 {
            task.abort();
        }
    }
}

pub(crate) trait Interrupted {
    fn interrupted() -> Self;
}

const INTERRUPTED: &str = "后台任务异常结束，请重试";

impl<T> Interrupted for Result<T, ApiError> {
    fn interrupted() -> Self {
        Err(ApiError::InvalidResponse(INTERRUPTED.into()))
    }
}

impl<T> Interrupted for Result<T, String> {
    fn interrupted() -> Self {
        Err(INTERRUPTED.into())
    }
}

impl<T> Interrupted for Result<T, &'static str> {
    fn interrupted() -> Self {
        Err(INTERRUPTED)
    }
}

impl<T> Interrupted for Option<T> {
    fn interrupted() -> Self {
        None
    }
}

#[derive(Default)]
pub(crate) enum Load<T> {
    #[default]
    Idle,
    Pending(Job<Result<T, ApiError>>),
    Ready(T),
    Failed(ApiError),
}

impl<T> Load<T> {
    pub(crate) fn value(&self) -> Option<&T> {
        match self {
            Self::Ready(value) => Some(value),
            _ => None,
        }
    }

    pub(crate) fn is_pending(&self) -> bool {
        matches!(self, Self::Pending(_))
    }

    pub(crate) fn invalidate(&mut self) {
        *self = Self::Idle;
    }

    pub(crate) fn poll(&mut self) {
        if let Self::Pending(job) = self
            && let Some(result) = job.poll()
        {
            *self = match result {
                Ok(value) => Self::Ready(value),
                Err(error) => Self::Failed(error),
            };
        }
    }
}

impl<T: Send + 'static> Load<T> {
    pub(crate) fn load<F>(
        &mut self,
        ui: &Ui<'_>,
        client: &Arc<Client>,
        start: impl FnOnce(Arc<Client>) -> F,
    ) -> &mut Self
    where
        F: Future<Output = Result<T, ApiError>> + Send + 'static,
    {
        if matches!(self, Self::Idle) {
            *self = Self::Pending(Job::new(ui, start(Arc::clone(client))));
        }
        self.poll();
        self
    }
}

pub(crate) struct Resource<K, T> {
    key: Option<K>,
    state: Load<T>,
}

impl<K, T> Default for Resource<K, T> {
    fn default() -> Self {
        Self {
            key: None,
            state: Load::Idle,
        }
    }
}

impl<K, T> Resource<K, T> {
    pub(crate) fn key(&self) -> Option<&K> {
        self.key.as_ref()
    }

    pub(crate) fn state(&self) -> &Load<T> {
        &self.state
    }

    pub(crate) fn state_mut(&mut self) -> &mut Load<T> {
        &mut self.state
    }

    pub(crate) fn value(&self) -> Option<&T> {
        self.state.value()
    }

    pub(crate) fn invalidate(&mut self) {
        *self = Self::default();
    }

    #[cfg(test)]
    pub(crate) fn ready(key: K, value: T) -> Self {
        Self {
            key: Some(key),
            state: Load::Ready(value),
        }
    }
}

impl<K: Clone + PartialEq, T: Send + 'static> Resource<K, T> {
    pub(crate) fn load<F>(
        &mut self,
        ui: &Ui<'_>,
        client: &Arc<Client>,
        key: &K,
        start: impl FnOnce(Arc<Client>, K) -> F,
    ) -> &mut Load<T>
    where
        F: Future<Output = Result<T, ApiError>> + Send + 'static,
    {
        if self.key() != Some(key) {
            self.state.invalidate();
            self.key = Some(key.clone());
        }
        self.state.load(ui, client, |api| start(api, key.clone()))
    }
}

pub(crate) type ApiAction<T> = Action<Result<T, ApiError>>;

pub(crate) struct Action<T>(Option<Job<T>>);

impl<T> Default for Action<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T: Send + 'static> Action<T> {
    pub(crate) fn request<F>(
        &mut self,
        ui: &Ui<'_>,
        client: &Arc<Client>,
        start: impl FnOnce(Arc<Client>) -> F,
    ) where
        F: Future<Output = T> + Send + 'static,
    {
        self.0
            .get_or_insert_with(|| Job::new(ui, start(Arc::clone(client))));
    }

    pub(crate) fn start(&mut self, ui: &Ui<'_>, future: impl Future<Output = T> + Send + 'static) {
        self.0.get_or_insert_with(|| Job::new(ui, future));
    }

    pub(crate) fn is_pending(&self) -> bool {
        self.0.is_some()
    }

    pub(crate) fn cancel(&mut self) {
        self.0 = None;
    }

    #[cfg(test)]
    pub(crate) fn controlled() -> (std::sync::mpsc::Sender<T>, Self) {
        let (sender, job) = Job::controlled();
        (sender, Self(Some(job)))
    }

    #[cfg(test)]
    pub(crate) fn pending() -> Self {
        Self(Some(Job::pending()))
    }
}

impl<T: Interrupted> Action<T> {
    pub(crate) fn poll(&mut self) -> Option<T> {
        let result = self.0.as_mut()?.poll()?;
        self.0 = None;
        Some(result)
    }
}

pub(crate) struct Stream<T, R = ()> {
    task: Job<R>,
    inbox: mpsc::Receiver<T>,
    capacity: usize,
}

pub(crate) struct Publisher<T> {
    out: mpsc::SyncSender<T>,
    redraw: cpui::Waker,
}

impl<T> Publisher<T> {
    pub(crate) fn publish(&self, items: impl IntoIterator<Item = T>) -> bool {
        let mut sent = false;
        for item in items {
            match self.out.try_send(item) {
                Ok(()) => sent = true,
                Err(mpsc::TrySendError::Full(_)) => break,
                Err(mpsc::TrySendError::Disconnected(_)) => return false,
            }
        }
        if sent {
            self.redraw.wake();
        }
        true
    }
}

impl<T, R: Send + 'static> Stream<T, R> {
    pub(crate) fn new<F>(
        ui: &Ui<'_>,
        capacity: usize,
        produce: impl FnOnce(Publisher<T>) -> F,
    ) -> Self
    where
        F: Future<Output = R> + Send + 'static,
    {
        let (out, inbox) = mpsc::sync_channel(capacity);
        let publisher = Publisher {
            out,
            redraw: ui.waker(),
        };
        Self {
            task: Job::new(ui, produce(publisher)),
            inbox,
            capacity,
        }
    }

    pub(crate) fn drain(&self) -> impl Iterator<Item = T> + '_ {
        self.inbox.try_iter().take(self.capacity)
    }

    pub(crate) fn poll(&mut self) -> Option<R>
    where
        R: Interrupted,
    {
        self.task.poll()
    }

    #[cfg(test)]
    pub(crate) fn fixture(capacity: usize, task: Job<R>) -> (mpsc::SyncSender<T>, Self) {
        let (sender, inbox) = mpsc::sync_channel(capacity);
        (
            sender,
            Self {
                task,
                inbox,
                capacity,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    use super::*;
    use tokio::sync::{Notify, oneshot};
    use tokio::time::timeout;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn immediate_results_cannot_race_waker_registration() -> anyhow::Result<()> {
        timeout(Duration::from_secs(5), async {
            for n in 0..256 {
                let notified = Arc::new(Notify::new());
                let signal = notified.clone();
                let mut job =
                    Job::spawn(cpui::Waker::new(move || signal.notify_one()), async move {
                        Some(n)
                    });
                loop {
                    notified.notified().await;
                    if let Some(value) = job.poll() {
                        assert_eq!(value, Some(n));
                        break;
                    }
                }
            }
        })
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn completion_wakes_an_idle_ui_and_is_delivered_once() -> anyhow::Result<()> {
        let notified = Arc::new(Notify::new());
        let signal = notified.clone();
        let (send, receive) = oneshot::channel();
        let mut job = Job::spawn(cpui::Waker::new(move || signal.notify_one()), async move {
            receive.await.map_err(|_| "取消")
        });
        assert!(job.poll().is_none());
        assert!(send.send(42).is_ok());
        timeout(Duration::from_secs(2), notified.notified()).await?;
        assert_eq!(job.poll(), Some(Ok(42)));
        assert_eq!(job.poll(), None);
        Ok(())
    }

    #[tokio::test]
    async fn panicking_request_wakes_the_ui_and_leaves_pending() -> anyhow::Result<()> {
        let notified = Arc::new(Notify::new());
        let signal = notified.clone();
        let mut load: Load<()> = Load::Pending(Job::spawn(
            cpui::Waker::new(move || signal.notify_one()),
            async { panic!("fixture") },
        ));
        timeout(Duration::from_secs(2), notified.notified()).await?;
        load.poll();
        assert!(matches!(load, Load::Failed(_)));
        Ok(())
    }

    struct Lookup {
        client: Arc<Client>,
        resource: Resource<u64, u64>,
        key: u64,
        requests: Vec<oneshot::Sender<Result<u64, ApiError>>>,
    }

    impl cpui::App for Lookup {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            self.resource.load(ui, &self.client, &self.key, |_, key| {
                let (send, receive) = oneshot::channel();
                self.requests.push(send);
                async move {
                    let value = receive
                        .await
                        .map_err(|_| ApiError::InvalidResponse("fixture".into()))??;
                    Ok(key + value)
                }
            });
        }
    }

    impl Lookup {
        async fn complete(&mut self, value: Result<u64, ApiError>) {
            let Some(send) = self.requests.pop() else {
                panic!("request missing")
            };
            assert!(send.send(value).is_ok());
            let Load::Pending(job) = self.resource.state_mut() else {
                panic!("not pending")
            };
            job.wait().await;
        }
    }

    #[tokio::test]
    async fn redraw_reuses_a_request_until_the_key_changes_or_it_is_invalidated()
    -> anyhow::Result<()> {
        let mut app = Lookup {
            client: Arc::new(Client::with_data_dir(None)?),
            resource: Resource::default(),
            key: 1,
            requests: Vec::new(),
        };
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(120., 80., 1.)?;
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        assert_eq!(app.requests.len(), 1);
        let mut stale = app.requests.remove(0);
        app.key = 2;
        ctx.frame(&mut screen, &mut app);
        timeout(Duration::from_secs(2), stale.closed()).await?;
        assert!(stale.send(Ok(9)).is_err());
        app.complete(Ok(10)).await;
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        assert_eq!(app.resource.value(), Some(&12));
        assert!(app.requests.is_empty());

        app.resource.invalidate();
        ctx.frame(&mut screen, &mut app);
        app.complete(Err(ApiError::Bilibili {
            code: -101,
            message: String::new(),
        }))
        .await;
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        assert!(matches!(app.resource.state(), Load::Failed(e) if e.is_login_required()));
        assert!(app.requests.is_empty());
        app.resource.invalidate();
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.requests.len(), 1);
        let mut active = app.requests.remove(0);
        drop(app);
        timeout(Duration::from_secs(2), active.closed()).await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_second_submit_cannot_replace_an_unconsumed_action() -> anyhow::Result<()> {
        struct Submit {
            client: Arc<Client>,
            action: ApiAction<usize>,
            count: usize,
        }
        impl cpui::App for Submit {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                self.action.request(ui, &self.client, |_| {
                    self.count += 1;
                    std::future::ready(Ok(self.count))
                });
            }
        }
        let mut app = Submit {
            client: Arc::new(Client::with_data_dir(None)?),
            action: ApiAction::default(),
            count: 0,
        };
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(120., 80., 1.)?;
        ctx.frame(&mut screen, &mut app);
        if let Some(job) = &mut app.action.0 {
            job.wait().await;
        }
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.count, 1);
        assert!(matches!(app.action.poll(), Some(Ok(1))));
        assert!(!app.action.is_pending());
        assert!(app.action.poll().is_none());
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.count, 2);
        app.action.cancel();
        assert!(app.action.poll().is_none());
        Ok(())
    }

    #[test]
    fn streams_bound_the_queue_and_wake_once_per_accepted_batch() {
        let calls = Arc::new(AtomicUsize::new(0));
        let wakes = calls.clone();
        let (out, inbox) = mpsc::sync_channel(2);
        let publisher = Publisher {
            out,
            redraw: cpui::Waker::new(move || {
                wakes.fetch_add(1, Ordering::Relaxed);
            }),
        };
        assert!(publisher.publish([1, 2, 3]));
        assert!(publisher.publish([4]));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(inbox.try_iter().collect::<Vec<_>>(), [1, 2]);
        drop(inbox);
        assert!(!publisher.publish([5]));
    }
}
