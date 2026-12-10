//! Finished-sample history queue/retry.

use super::*;

#[derive(Clone)]
pub(crate) struct HistoryRecord {
    pub(crate) sample_id: String,
    pub(crate) sample: HistorySample,
    pub(crate) attempts: u8,
    pub(crate) retry_at: Duration,
    pub(crate) failed: bool,
}

#[derive(Clone)]
pub(crate) enum HistorySample {
    Legacy {
        repo: PathBuf,
        provider: String,
        sample: crate::store::Sample,
    },
    Finished(i64),
}

pub(crate) struct RetryState {
    pub(crate) attempts: u8,
    pub(crate) retry_at: Duration,
    pub(crate) failed: bool,
}

impl<B: Backend> Engine<B> {
    pub(crate) fn save_legacy_history(
        &mut self,
        agent: &Agent,
        sample: crate::store::Sample,
    ) -> Result<()> {
        let Some(ownership) = agent.ownership.as_ref() else {
            return Ok(());
        };
        let sample_id = format!(
            "{}:{}:{}",
            agent.id.0, ownership.root_pid, ownership.root_start_ticks
        );
        if !self.queue_history(
            sample_id,
            HistorySample::Legacy {
                repo: agent.repo.clone(),
                provider: agent.provider.clone(),
                sample,
            },
        ) {
            self.history_failures = self.history_failures.saturating_add(1);
            bail!(
                "history queue full; failed to retain sample for {}",
                agent.id
            );
        }
        self.submit_pending_history(self.start.elapsed());
        Ok(())
    }

    pub(crate) fn retry_finished_history(&mut self, launch: i64) {
        if self.queue_history(
            FinishedSample::sample_id(launch),
            HistorySample::Finished(launch),
        ) {
            self.submit_pending_history(self.start.elapsed());
        }
    }

    pub(crate) fn queue_history(&mut self, sample_id: String, sample: HistorySample) -> bool {
        if self.pending_history_ids.contains(&sample_id) {
            return true;
        }
        if self.pending_history_ids.len() >= HISTORY_PENDING_CAPACITY {
            return false;
        }
        self.pending_history_ids.insert(sample_id.clone());
        self.pending_history.push_back(HistoryRecord {
            sample_id,
            sample,
            attempts: 0,
            retry_at: Duration::ZERO,
            failed: false,
        });
        true
    }

    pub(crate) fn reload_pending_history(&mut self, now: Duration) {
        if self.pending_history_ids.len() < HISTORY_PENDING_CAPACITY {
            match self.store.pending_history(HISTORY_PENDING_CAPACITY) {
                Ok(launches) => {
                    for launch in launches {
                        if !self.queue_history(
                            FinishedSample::sample_id(launch),
                            HistorySample::Finished(launch),
                        ) {
                            break;
                        }
                    }
                }
                Err(err) => eprintln!("vivarium: cannot reload pending agent history: {err}"),
            }
        }
        self.submit_pending_history(now);
    }

    pub(crate) fn submit_pending_history(&mut self, now: Duration) {
        let queued = self.pending_history.len();
        for _ in 0..queued {
            let Some(record) = self.pending_history.pop_front() else {
                break;
            };
            if now < record.retry_at {
                self.pending_history.push_back(record);
                continue;
            }
            let paths = self.paths.clone();
            let task_record = record.clone();
            let task = Box::new(move |_: &B| {
                let result = (|| -> Result<()> {
                    let database = paths.state.join("vivarium.sqlite3");
                    match &task_record.sample {
                        HistorySample::Legacy {
                            repo,
                            provider,
                            sample,
                        } => {
                            let config = load_config(&paths.config, Some(&repo))?;
                            if let Some(provider) = config.agents.get(provider) {
                                let signature = CommandSignature::new(
                                    repo.clone(),
                                    std::slice::from_ref(&provider.cmd),
                                );
                                Store::connect(&database)?.sample_once(
                                    &signature_string(&signature)?,
                                    &sample,
                                    &task_record.sample_id,
                                )?;
                            }
                        }
                        HistorySample::Finished(launch) => {
                            Store::connect(&database)?.retry_finished_sample(*launch)?;
                        }
                    }
                    Ok(())
                })();
                Completion::HistorySaved(task_record, result)
            });
            if let Err(err) = self.workers.submit(task, Lane::Monitor) {
                self.defer_history(record, now, &err.to_string());
                break;
            }
        }
    }

    pub(crate) fn defer_history(&mut self, mut record: HistoryRecord, now: Duration, error: &str) {
        let was_failed = record.failed;
        record.attempts = record.attempts.saturating_add(1).min(HISTORY_RETRY_LIMIT);
        record.failed = record.attempts == HISTORY_RETRY_LIMIT;
        if record.failed && !was_failed {
            self.history_failures = self.history_failures.saturating_add(1);
        }
        let delay = if record.failed {
            HISTORY_FAILED_RETRY_DELAY
        } else {
            Duration::from_secs(1_u64 << (record.attempts - 1)).min(HISTORY_RETRY_MAX_DELAY)
        };
        record.retry_at = now.saturating_add(delay);
        if record.failed {
            eprintln!(
                "vivarium: agent history for {} exhausted {} retries; retaining it and retrying in {}s: {error}",
                record.sample_id,
                HISTORY_RETRY_LIMIT,
                delay.as_secs()
            );
        } else {
            eprintln!(
                "vivarium: cannot save agent history for {} (attempt {}): {error}",
                record.sample_id, record.attempts
            );
        }
        self.pending_history.push_back(record);
    }

    pub(crate) fn retire_agent_shims(&mut self, id: &AgentId) -> Result<()> {
        if retire_shims(&self.paths.runtime, id)? {
            self.shims_dirty = true;
            self.clean_retired_shims();
        }
        Ok(())
    }

    pub(crate) fn clean_retired_shims(&mut self) {
        if self.shims_cleanup_active || !self.shims_dirty {
            return;
        }
        let path = self.paths.runtime.join(RETIRED_SHIMS);
        let clean = Box::new(move |_: &B| {
            match std::fs::read_dir(path) {
                Ok(entries) => {
                    for entry in entries {
                        if entry
                            .and_then(|entry| std::fs::remove_dir_all(entry.path()))
                            .is_err()
                        {
                            eprintln!("vivarium: cannot delete retired PATH shims");
                        }
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => eprintln!("vivarium: cannot read retired PATH shims"),
            }
            Completion::ShimCleanup
        });
        if self.workers.submit(clean, Lane::Monitor).is_ok() {
            self.shims_dirty = false;
            self.shims_cleanup_active = true;
        }
    }
}
