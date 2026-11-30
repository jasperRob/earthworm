use std::collections::{HashSet, VecDeque};

use tokio::sync::mpsc::UnboundedSender;

use super::App;
use crate::{
    action::{Action, JobCompletion},
    pending::{JobId, Pending},
};

/// How many queued jobs may run at once. Jobs such as removing a worktree delete or write many
/// files, and running a batch of them together saturates the disk and slows down the machine.
pub(super) const MAX_CONCURRENT_JOBS: usize = 2;

impl App {
    /// Spawns a job right away and reports it as pending until its completion has been handled
    pub(super) fn spawn_tracked_job<T, Work, Complete>(
        &mut self,
        pending: Pending,
        work: Work,
        complete: Complete,
    ) -> color_eyre::Result<()>
    where
        T: Send + 'static,
        Work: FnOnce() -> color_eyre::Result<T> + Send + 'static,
        Complete: FnOnce(Result<T, String>) -> JobCompletion + Send + 'static,
    {
        let id = self.track_job(pending);
        spawn_job(self.action_tx.clone(), work, move |result| {
            Action::JobFinished(id, complete(result))
        });
        self.broadcast_state()
    }

    /// Adds a job to the job queue, where it is reported as pending and queued until a slot frees
    /// up for it to run, and as pending until its completion has been handled
    pub(super) fn queue_tracked_job<T, Work, Complete>(
        &mut self,
        mut pending: Pending,
        work: Work,
        complete: Complete,
    ) -> color_eyre::Result<()>
    where
        T: Send + 'static,
        Work: FnOnce() -> color_eyre::Result<T> + Send + 'static,
        Complete: FnOnce(Result<T, String>) -> JobCompletion + Send + 'static,
    {
        pending.queued = true;
        let id = self.track_job(pending);
        let tx = self.action_tx.clone();
        self.job_queue.push(
            id,
            Box::new(move || {
                spawn_job(tx, work, move |result| {
                    Action::JobFinished(id, complete(result))
                });
            }),
        );
        self.start_queued_jobs();
        self.broadcast_state()
    }

    /// Ends a finished job's hold on its queue slot, if it had one, and starts the next ones
    pub(super) fn release_job_slot(&mut self, id: JobId) {
        if self.job_queue.finish(id) {
            self.start_queued_jobs();
        }
    }

    /// Starts queued jobs while slots are free, marking them as running
    fn start_queued_jobs(&mut self) {
        for id in self.job_queue.start_ready() {
            if let Some(pending) = self.pending.get_mut(&id) {
                pending.queued = false;
            }
        }
    }

    /// Reports a new job as pending, returning its id
    fn track_job(&mut self, pending: Pending) -> JobId {
        let id = self.next_job_id;
        self.next_job_id += 1;
        self.pending.insert(id, pending);
        id
    }
}

/// Starts a queued job's work
type StartJob = Box<dyn FnOnce() + Send>;

/// Jobs waiting for, or holding, one of a limited number of slots to run in. Waiting jobs are
/// started in the order they were queued.
pub(super) struct JobQueue {
    limit: usize,
    waiting: VecDeque<(JobId, StartJob)>,
    running: HashSet<JobId>,
}

impl JobQueue {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            limit,
            waiting: VecDeque::new(),
            running: HashSet::new(),
        }
    }

    pub(super) fn push(&mut self, id: JobId, start: StartJob) {
        self.waiting.push_back((id, start));
    }

    /// Frees the slot of a finished job. Returns false if the job did not run from this queue.
    pub(super) fn finish(&mut self, id: JobId) -> bool {
        self.running.remove(&id)
    }

    /// Starts waiting jobs while slots are free, returning their ids
    pub(super) fn start_ready(&mut self) -> Vec<JobId> {
        let mut started = Vec::new();
        while self.running.len() < self.limit {
            let Some((id, start)) = self.waiting.pop_front() else {
                break;
            };
            self.running.insert(id);
            start();
            started.push(id);
        }
        started
    }
}

pub(super) fn spawn_job<T, Work, Complete>(
    tx: UnboundedSender<Action>,
    work: Work,
    complete: Complete,
) where
    T: Send + 'static,
    Work: FnOnce() -> color_eyre::Result<T> + Send + 'static,
    Complete: FnOnce(Result<T, String>) -> Action + Send + 'static,
{
    tokio::spawn(async move {
        let joined =
            tokio::task::spawn_blocking(move || work().map_err(|error| error.to_string())).await;

        let result = match joined {
            Ok(result) => result,
            Err(error) => Err(format!("Background job failed: {error}")),
        };

        let _ = tx.send(complete(result));
    });
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };

    use color_eyre::eyre::eyre;
    use tokio::{
        sync::{mpsc, oneshot},
        time::timeout,
    };

    use super::{JobQueue, spawn_job};
    use crate::{action::Action, pending::JobId};

    /// A queue of the given jobs, and the ids of those whose work has started, in order
    fn queue(limit: usize, ids: &[JobId]) -> (JobQueue, Arc<Mutex<Vec<JobId>>>) {
        let started = Arc::new(Mutex::new(Vec::new()));
        let mut queue = JobQueue::new(limit);
        for &id in ids {
            let started = started.clone();
            queue.push(id, Box::new(move || started.lock().unwrap().push(id)));
        }
        (queue, started)
    }

    #[test]
    fn test_job_queue_starts_only_up_to_its_limit() {
        let (mut queue, started) = queue(2, &[1, 2, 3]);
        assert_eq!(queue.start_ready(), [1, 2]);
        assert_eq!(*started.lock().unwrap(), [1, 2]);
        assert!(queue.start_ready().is_empty());
    }

    #[test]
    fn test_job_queue_starts_next_in_order_when_a_slot_frees() {
        let (mut queue, started) = queue(2, &[1, 2, 3, 4]);
        queue.start_ready();
        assert!(queue.finish(2));
        assert_eq!(queue.start_ready(), [3]);
        assert!(queue.finish(1));
        assert_eq!(queue.start_ready(), [4]);
        assert_eq!(*started.lock().unwrap(), [1, 2, 3, 4]);
    }

    #[test]
    fn test_job_queue_finish_ignores_jobs_it_is_not_running() {
        let (mut queue, started) = queue(1, &[1, 2]);
        queue.start_ready();
        // Waiting, and never queued
        assert!(!queue.finish(2));
        assert!(!queue.finish(7));
        assert!(queue.start_ready().is_empty());
        assert_eq!(*started.lock().unwrap(), [1]);
    }

    async fn run<T: Send + 'static>(
        work: impl FnOnce() -> color_eyre::Result<T> + Send + 'static,
    ) -> Result<T, String> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (result_tx, result_rx) = oneshot::channel();
        spawn_job(tx, work, move |result| {
            let _ = result_tx.send(result);
            Action::Tick
        });
        // The completion action must still reach the app's channel
        let action = timeout(Duration::from_secs(5), rx.recv()).await.unwrap();
        assert_eq!(action, Some(Action::Tick));
        result_rx.await.unwrap()
    }

    #[tokio::test]
    async fn test_spawn_job_sends_ok_result() {
        assert_eq!(run(|| Ok(42)).await, Ok(42));
    }

    #[tokio::test]
    async fn test_spawn_job_sends_error_as_string() {
        assert_eq!(
            run::<()>(|| Err(eyre!("boom"))).await,
            Err("boom".to_string())
        );
    }

    #[tokio::test]
    async fn test_spawn_job_reports_panic() {
        let result = run::<()>(|| panic!("boom")).await;
        assert!(result.unwrap_err().starts_with("Background job failed"));
    }
}
