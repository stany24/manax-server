//! The background task queue (the C# `BackgroundTaskService`). Request handlers queue work with [`Tasks::add`], which
//! never waits. At most [`MAX_RUNNING`] tasks run at once, each on a blocking thread; the waiting ones start by
//! priority, then in the order they were queued, and none starts while a task of a higher priority runs. A task equal
//! to one waiting or running (same [`TaskKey`]) is dropped. The running and waiting counts by task name are pushed
//! as `RunningTasks` on every change.
//!
//! On shutdown, [`Tasks::stop`] turns new tasks away and waits for the running and waiting ones (an upload is
//! answered once queued) until the deadline; tasks cannot be cancelled, so what is left then dies with the process.

use std::collections::BTreeMap;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, MutexGuard};

use manax_library::dto::permission::Permission;
use manax_library::notification::Notification;
use tokio::runtime::Handle;
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::hub::{Audience, Hub};

/// Tasks running at once.
pub const MAX_RUNNING: usize = 6;

/// The C# `TaskPriority`: the lower the value, the sooner the task starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TaskPriority {
    PersonPosterFix = 3,
    BannerFix = 4,
    PosterFix = 5,
    ChapterFix = 10,
    SerieFix = 15,
}

/// What tells two tasks apart: a task whose key is waiting or running is dropped. One variant per task type, with
/// what makes two of them do the same work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskKey {
    /// The queue's own tests.
    #[doc(hidden)]
    Test(u32),
    PosterFix {
        serie_id: i64,
        quality_lowered: bool,
    },
    BannerFix {
        serie_id: i64,
        quality_lowered: bool,
    },
    PersonPosterFix {
        person_id: i64,
        quality_lowered: bool,
    },
    NewChapter {
        serie_id: i64,
        number: u32,
        uploader_id: i64,
    },
    SerieFix {
        serie_id: i64,
    },
    /// Any two replacements of a chapter are one task.
    ChapterReplacement {
        chapter_id: i64,
    },
}

pub trait BackgroundTask: Send + 'static {
    /// Shown to the clients in `RunningTasks` and written in the log.
    fn name(&self) -> &'static str;
    fn priority(&self) -> TaskPriority;
    fn key(&self) -> TaskKey;
    /// Runs on a blocking thread. A panic is logged and ends the task only.
    fn run(self: Box<Self>);
}

type Publish = Box<dyn Fn(BTreeMap<String, i32>) + Send + Sync>;

struct Running {
    id: u64,
    name: &'static str,
    priority: TaskPriority,
    key: TaskKey,
}

#[derive(Default)]
struct Queue {
    /// By priority, then by the order they were queued in.
    waiting: BTreeMap<(TaskPriority, u64), Box<dyn BackgroundTask>>,
    running: Vec<Running>,
    next_id: u64,
    stopping: bool,
}

struct Inner {
    queue: Mutex<Queue>,
    runtime: Handle,
    publish: Publish,
    /// Raised once stopping when nothing is left.
    drained: Notify,
}

#[derive(Clone)]
pub struct Tasks(Arc<Inner>);

impl Tasks {
    /// Pushes the counts to the users holding `ReadServerStats`. Needs a Tokio runtime.
    pub fn new(hub: Hub) -> Self {
        Self::with_publish(Box::new(move |counts| {
            hub.notify(
                Audience::Permission(Permission::ReadServerStats),
                Notification::RunningTasks(counts),
            );
        }))
    }

    fn with_publish(publish: Publish) -> Self {
        Self(Arc::new(Inner {
            queue: Mutex::new(Queue::default()),
            runtime: Handle::current(),
            publish,
            drained: Notify::new(),
        }))
    }

    /// Queues the task unless an equal one is waiting or running, or the server is stopping; tells whether it was.
    pub fn add(&self, task: Box<dyn BackgroundTask>) -> bool {
        let mut queue = self.queue();
        let added = Self::enqueue(&mut queue, task);
        if added {
            self.start(&mut queue);
        }
        added
    }

    /// Tasks queued and not started yet.
    pub fn waiting_count(&self) -> usize {
        self.queue().waiting.len()
    }

    pub fn is_stopping(&self) -> bool {
        self.queue().stopping
    }

    /// As [`Tasks::add`] for each, publishing the counts once: one message per task would overflow the push channel.
    pub fn add_all(&self, tasks: Vec<Box<dyn BackgroundTask>>) {
        let mut queue = self.queue();
        let mut added = false;
        for task in tasks {
            added |= Self::enqueue(&mut queue, task);
        }
        if added {
            self.start(&mut queue);
        }
    }

    fn enqueue(queue: &mut Queue, task: Box<dyn BackgroundTask>) -> bool {
        let name = task.name();
        if queue.stopping {
            tracing::warn!(task = name, "task refused, the server is stopping");
            return false;
        }
        let key = task.key();
        let equal_waiting = queue.waiting.values().any(|waiting| waiting.key() == key);
        if equal_waiting || queue.running.iter().any(|running| running.key == key) {
            tracing::debug!(task = name, "task skipped, an equal one is already waiting or running");
            return false;
        }
        let id = queue.next_id;
        queue.next_id += 1;
        queue.waiting.insert((task.priority(), id), task);
        tracing::debug!(task = name, "task queued");
        true
    }

    /// Turns new tasks away, then waits for the running and waiting ones until the deadline.
    pub async fn stop(&self, deadline: Instant) {
        let (running, waiting) = {
            let mut queue = self.queue();
            queue.stopping = true;
            (queue.running.len(), queue.waiting.len())
        };
        if running + waiting == 0 {
            return;
        }
        tracing::info!(
            count = running + waiting,
            running,
            waiting,
            "completing the background tasks before shutting down"
        );
        if tokio::time::timeout_at(deadline, self.0.drained.notified())
            .await
            .is_ok()
        {
            tracing::info!("every background task completed, shutting down");
        } else {
            let waiting = self.queue().waiting.len();
            tracing::warn!(
                waiting,
                "server stopped before the background tasks ended, {waiting} never started"
            );
        }
    }

    /// Starts what may start, then publishes the counts. Holding the queue, so the counts go out in order.
    fn start(&self, queue: &mut Queue) {
        while queue.running.len() < MAX_RUNNING {
            let Some(entry) = queue.waiting.first_entry() else {
                break;
            };
            let priority = entry.key().0;
            if queue.running.iter().any(|running| running.priority < priority) {
                break;
            }
            let ((_, id), task) = entry.remove_entry();
            let name = task.name();
            queue.running.push(Running {
                id,
                name,
                priority,
                key: task.key(),
            });
            tracing::info!(task = name, "task started");
            let tasks = self.clone();
            self.0.runtime.spawn_blocking(move || {
                if std::panic::catch_unwind(AssertUnwindSafe(|| task.run())).is_err() {
                    tracing::error!(task = name, "error while executing background task");
                }
                tracing::info!(task = name, "task ended");
                tasks.ended(id);
            });
        }
        (self.0.publish)(counts(queue));
    }

    fn ended(&self, id: u64) {
        let mut queue = self.queue();
        queue.running.retain(|running| running.id != id);
        // A waiting task always starts once nothing runs, so the queue drains.
        self.start(&mut queue);
        if queue.stopping {
            let left = queue.running.len() + queue.waiting.len();
            if left == 0 {
                self.0.drained.notify_one();
            } else {
                tracing::info!(count = left, "background tasks left to complete before shutting down");
            }
        }
    }

    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.0.queue.lock().unwrap()
    }
}

/// Running and waiting tasks by name.
fn counts(queue: &Queue) -> BTreeMap<String, i32> {
    let mut counts = BTreeMap::new();
    let names = queue.running.iter().map(|running| running.name);
    for name in names.chain(queue.waiting.values().map(|waiting| waiting.name())) {
        *counts.entry(name.to_owned()).or_insert(0) += 1;
    }
    counts
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    /// What the test tasks did, in order: `start <label>` and `end <label>`.
    #[derive(Clone, Default)]
    struct Journal(Arc<Mutex<Vec<String>>>);

    impl Journal {
        fn write(&self, line: String) {
            self.0.lock().unwrap().push(line);
        }

        fn lines(&self) -> Vec<String> {
            self.0.lock().unwrap().clone()
        }

        fn started(&self) -> usize {
            self.lines().iter().filter(|line| line.starts_with("start")).count()
        }

        fn position(&self, line: &str) -> usize {
            let lines = self.lines();
            lines
                .iter()
                .position(|written| written == line)
                .unwrap_or_else(|| panic!("{line} in {lines:?}"))
        }
    }

    struct TestTask {
        label: &'static str,
        key: u32,
        priority: TaskPriority,
        journal: Journal,
        /// Runs until a message comes or the sender is dropped.
        gate: Option<mpsc::Receiver<()>>,
        panics: bool,
    }

    impl BackgroundTask for TestTask {
        fn name(&self) -> &'static str {
            self.label
        }

        fn priority(&self) -> TaskPriority {
            self.priority
        }

        fn key(&self) -> TaskKey {
            TaskKey::Test(self.key)
        }

        fn run(self: Box<Self>) {
            self.journal.write(format!("start {}", self.label));
            if let Some(gate) = &self.gate {
                let _ = gate.recv();
            }
            self.journal.write(format!("end {}", self.label));
            assert!(!self.panics, "test task panics");
        }
    }

    struct Fixture {
        tasks: Tasks,
        journal: Journal,
        published: Arc<Mutex<Vec<BTreeMap<String, i32>>>>,
        next_key: u32,
    }

    impl Fixture {
        fn new() -> Self {
            let published = Arc::new(Mutex::new(Vec::new()));
            let sink = published.clone();
            Self {
                tasks: Tasks::with_publish(Box::new(move |counts| sink.lock().unwrap().push(counts))),
                journal: Journal::default(),
                published,
                next_key: 0,
            }
        }

        fn task(&mut self, label: &'static str, priority: TaskPriority) -> TestTask {
            self.next_key += 1;
            TestTask {
                label,
                key: self.next_key,
                priority,
                journal: self.journal.clone(),
                gate: None,
                panics: false,
            }
        }

        /// Queues a task that runs until the returned sender is used or dropped.
        fn add_blocking(&mut self, label: &'static str, priority: TaskPriority) -> mpsc::Sender<()> {
            let (release, gate) = mpsc::channel();
            let task = TestTask {
                gate: Some(gate),
                ..self.task(label, priority)
            };
            assert!(self.tasks.add(Box::new(task)));
            release
        }

        fn add(&mut self, label: &'static str, priority: TaskPriority) {
            let task = self.task(label, priority);
            assert!(self.tasks.add(Box::new(task)));
        }

        fn last_published(&self) -> BTreeMap<String, i32> {
            self.published.lock().unwrap().last().cloned().unwrap()
        }
    }

    async fn wait_until(because: &str, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting for {because}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Long enough for a task wrongly started to show up in the journal.
    async fn settle() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    fn counts_of(entries: &[(&str, i32)]) -> BTreeMap<String, i32> {
        entries.iter().map(|(name, count)| (name.to_string(), *count)).collect()
    }

    #[tokio::test]
    async fn tasks_start_by_priority_then_in_queued_order() {
        let mut fixture = Fixture::new();
        let release = fixture.add_blocking("gate", TaskPriority::PersonPosterFix);
        fixture.add("serie", TaskPriority::SerieFix);
        fixture.add("chapter 1", TaskPriority::ChapterFix);
        fixture.add("poster", TaskPriority::PosterFix);
        fixture.add("chapter 2", TaskPriority::ChapterFix);
        settle().await;
        assert_eq!(
            fixture.journal.lines(),
            ["start gate"],
            "lower priorities wait for the running gate"
        );

        drop(release);
        let journal = fixture.journal.clone();
        wait_until("every task", || journal.lines().len() == 10).await;
        let at = |line| journal.position(line);
        assert!(at("end gate") < at("start poster"));
        for (start, end) in [
            ("start chapter 1", "end chapter 1"),
            ("start chapter 2", "end chapter 2"),
        ] {
            assert!(at("end poster") < at(start));
            assert!(at(end) < at("start serie"));
        }
        assert_eq!(fixture.last_published(), BTreeMap::new());
    }

    #[tokio::test]
    async fn the_same_priority_starts_in_queued_order() {
        let mut fixture = Fixture::new();
        let mut releases: Vec<_> = (0..MAX_RUNNING)
            .map(|_| fixture.add_blocking("filler", TaskPriority::ChapterFix))
            .collect();
        let _first = fixture.add_blocking("first", TaskPriority::ChapterFix);
        let _second = fixture.add_blocking("second", TaskPriority::ChapterFix);

        drop(releases.pop());
        let journal = fixture.journal.clone();
        wait_until("a seventh start", || journal.started() == MAX_RUNNING + 1).await;
        settle().await;
        assert_eq!(journal.started(), MAX_RUNNING + 1);
        assert!(journal.lines().contains(&"start first".to_owned()));
    }

    #[tokio::test]
    async fn at_most_six_tasks_run_at_once() {
        let mut fixture = Fixture::new();
        let mut releases: Vec<_> = (0..MAX_RUNNING + 2)
            .map(|_| fixture.add_blocking("chapter", TaskPriority::ChapterFix))
            .collect();
        let journal = fixture.journal.clone();
        wait_until("six starts", || journal.started() == MAX_RUNNING).await;
        settle().await;
        assert_eq!(journal.started(), MAX_RUNNING);
        assert_eq!(fixture.last_published(), counts_of(&[("chapter", 8)]));

        drop(releases.remove(0));
        wait_until("a seventh start", || journal.started() == MAX_RUNNING + 1).await;
        settle().await;
        assert_eq!(journal.started(), MAX_RUNNING + 1);
        assert_eq!(fixture.last_published(), counts_of(&[("chapter", 7)]));

        releases.clear();
        wait_until("every task", || journal.lines().len() == 16).await;
        let published = fixture.published.clone();
        wait_until("empty counts", || {
            published.lock().unwrap().last() == Some(&BTreeMap::new())
        })
        .await;
    }

    #[tokio::test]
    async fn an_equal_task_waiting_or_running_is_dropped() {
        let mut fixture = Fixture::new();
        let release_gate = fixture.add_blocking("gate", TaskPriority::PersonPosterFix);
        let waiting = fixture.task("waiting", TaskPriority::SerieFix);
        let key = waiting.key;
        assert!(fixture.tasks.add(Box::new(waiting)));
        let journal = fixture.journal.clone();
        wait_until("the gate", || journal.started() == 1).await;

        let running_twin = TestTask {
            key: 1,
            ..fixture.task("gate", TaskPriority::PersonPosterFix)
        };
        assert!(!fixture.tasks.add(Box::new(running_twin)), "equal to the running one");
        let waiting_twin = TestTask {
            key,
            ..fixture.task("waiting", TaskPriority::SerieFix)
        };
        assert!(!fixture.tasks.add(Box::new(waiting_twin)), "equal to the waiting one");
        assert_eq!(fixture.last_published(), counts_of(&[("gate", 1), ("waiting", 1)]));

        drop(release_gate);
        wait_until("both tasks", || journal.lines().len() == 4).await;
        settle().await;
        assert_eq!(journal.started(), 2);

        let again = TestTask {
            key,
            ..fixture.task("waiting", TaskPriority::SerieFix)
        };
        assert!(fixture.tasks.add(Box::new(again)), "queued again once ended");
    }

    #[tokio::test]
    async fn a_panicking_task_ends_alone() {
        let mut fixture = Fixture::new();
        let panicking = TestTask {
            panics: true,
            ..fixture.task("panics", TaskPriority::SerieFix)
        };
        assert!(fixture.tasks.add(Box::new(panicking)));
        let journal = fixture.journal.clone();
        wait_until("the panic", || journal.lines().len() == 2).await;
        fixture.add("after", TaskPriority::SerieFix);
        wait_until("the next task", || journal.lines().len() == 4).await;
    }

    #[tokio::test]
    async fn stop_waits_for_running_and_waiting_tasks_and_refuses_new_ones() {
        let mut fixture = Fixture::new();
        let release = fixture.add_blocking("gate", TaskPriority::PersonPosterFix);
        fixture.add("waiting", TaskPriority::SerieFix);

        let tasks = fixture.tasks.clone();
        let stopped = tokio::spawn(async move { tasks.stop(Instant::now() + Duration::from_secs(10)).await });
        settle().await;
        assert!(!stopped.is_finished());
        let refused = fixture.task("late", TaskPriority::SerieFix);
        assert!(!fixture.tasks.add(Box::new(refused)));

        drop(release);
        stopped.await.unwrap();
        assert_eq!(
            fixture.journal.lines(),
            ["start gate", "end gate", "start waiting", "end waiting"]
        );
    }

    #[tokio::test]
    async fn stop_gives_up_at_the_deadline() {
        let mut fixture = Fixture::new();
        let _release = fixture.add_blocking("gate", TaskPriority::SerieFix);
        let deadline = Instant::now() + Duration::from_millis(50);
        tokio::time::timeout(Duration::from_secs(10), fixture.tasks.stop(deadline))
            .await
            .unwrap();
        assert_eq!(fixture.journal.lines(), ["start gate"]);
    }

    #[tokio::test]
    async fn stop_with_nothing_queued_returns_at_once() {
        let fixture = Fixture::new();
        fixture.tasks.stop(Instant::now() + Duration::from_secs(10)).await;
        let refused = Fixture::new().task("late", TaskPriority::SerieFix);
        assert!(!fixture.tasks.add(Box::new(refused)));
    }
}
