//! Worker pools/lanes/scheduling primitives.

use super::*;

pub(crate) type Task<B> = Box<dyn FnOnce(&B) -> Completion + Send>;

pub(crate) type Responder = mpsc::Sender<Response>;

pub(crate) struct Workers<B> {
    pub(super) lifecycle: Pool<B>,
    pub(super) monitor: Pool<B>,
    pub(super) stop: Pool<B>,
    pub(super) control: Pool<B>,
    pub(super) completions: mpsc::Receiver<(Lane, Completion)>,
}

pub(crate) struct Pool<B> {
    pub(super) jobs: mpsc::SyncSender<Task<B>>,
    pub(super) capacity: usize,
    pub(super) pending: usize,
}

#[derive(Clone, Copy)]
pub(crate) enum Lane {
    Lifecycle,
    Monitor,
    Stop,
    Control,
}

#[derive(Debug, thiserror::Error)]
#[error("vivarium daemon is busy, retry")]
pub(crate) struct Busy;

#[derive(Debug, thiserror::Error)]
#[error("Trusted command or hooks for agent '{0}' changed or were removed. Restore the previous trusted config or start a new agent.")]
pub(crate) struct ProviderChanged(pub(super) String);

pub(crate) fn skip_busy(err: anyhow::Error) -> Result<()> {
    if err.is::<Busy>() {
        Ok(())
    } else {
        Err(err)
    }
}

impl<B: Backend> Workers<B> {
    pub(crate) fn new(backend: Arc<B>, workers: usize) -> Result<Self> {
        let (complete, completions) = mpsc::channel();
        Ok(Self {
            lifecycle: Self::pool(Lane::Lifecycle, workers, workers * 4, &backend, &complete)?,
            monitor: Self::pool(
                Lane::Monitor,
                MONITOR_WORKERS,
                MONITOR_CAPACITY,
                &backend,
                &complete,
            )?,
            stop: Self::pool(Lane::Stop, STOP_WORKERS, STOP_CAPACITY, &backend, &complete)?,
            control: Self::pool(
                Lane::Control,
                CONTROL_WORKERS,
                CONTROL_CAPACITY,
                &backend,
                &complete,
            )?,
            completions,
        })
    }

    pub(crate) fn pool(
        lane: Lane,
        count: usize,
        capacity: usize,
        backend: &Arc<B>,
        complete: &mpsc::Sender<(Lane, Completion)>,
    ) -> Result<Pool<B>> {
        let name = match lane {
            Lane::Lifecycle => "lifecycle",
            Lane::Monitor => "monitor",
            Lane::Stop => "stop",
            Lane::Control => "control",
        };
        let (jobs, queue) = mpsc::sync_channel::<Task<B>>(capacity);
        let queue = Arc::new(Mutex::new(queue));
        for index in 0..count {
            let (queue, complete, backend) = (queue.clone(), complete.clone(), backend.clone());
            std::thread::Builder::new()
                .name(format!("vivarium-{name}-{index}"))
                .spawn(move || loop {
                    let task = queue.lock().expect("worker queue poisoned").recv();
                    let Ok(task) = task else { break };
                    if complete.send((lane, task(&backend))).is_err() {
                        break;
                    }
                })?;
        }
        Ok(Pool {
            jobs,
            capacity,
            pending: 0,
        })
    }

    pub(crate) fn pool_mut(&mut self, lane: Lane) -> &mut Pool<B> {
        match lane {
            Lane::Lifecycle => &mut self.lifecycle,
            Lane::Monitor => &mut self.monitor,
            Lane::Stop => &mut self.stop,
            Lane::Control => &mut self.control,
        }
    }

    pub(crate) fn submit(&mut self, task: Task<B>, lane: Lane) -> Result<()> {
        let pool = self.pool_mut(lane);
        // Count queued, running and completed-but-undrained jobs together.
        anyhow::ensure!(pool.pending < pool.capacity, Busy);
        match pool.jobs.try_send(task) {
            Ok(()) => pool.pending += 1,
            Err(TrySendError::Full(_)) => return Err(Busy.into()),
            Err(TrySendError::Disconnected(_)) => bail!("workers unavailable"),
        };
        Ok(())
    }

    pub(crate) fn lifecycle_available(&self) -> bool {
        self.lifecycle.pending < self.lifecycle.capacity
    }

    pub(crate) fn pending(&self) -> usize {
        self.lifecycle.pending + self.monitor.pending + self.stop.pending + self.control.pending
    }

    pub(crate) fn timeout(&self, until_tick: Duration) -> Duration {
        if self.pending() != 0 {
            until_tick.min(COMPLETION_INTERVAL)
        } else {
            until_tick
        }
    }
}
