//! Run-launch worker body.

use super::*;

pub(crate) struct PreparedRun {
    pub(super) repo: PathBuf,
    pub(super) config: Config,
    pub(super) binary: Option<BinaryIdentity>,
}

pub(crate) fn run_binary(run: &Run, repo: &Path, config: &Config) -> Option<BinaryIdentity> {
    let provider = config.agents.get(&run.agent)?;
    if run.memory_reserve_bytes.is_some()
        || (provider.memory_reserve_mb.is_some() && !config.repo_reserve_needs_estimate(&run.agent))
    {
        return None;
    }
    binary_identity(repo, &provider.cmd)
}

pub(crate) fn launch<B: Backend>(
    backend: &B,
    paths: &Paths,
    agent: &Agent,
    limits: &Limits,
    token: &AtomicBool,
    persisted: &mut Option<OwnershipRecord>,
) -> Result<()> {
    check_cancelled(token)?;
    let config = load_config(&paths.config, Some(&agent.repo))?;
    check_cancelled(token)?;
    // The validated repo overlay cannot add agents or change cmd or hooks.
    let provider = config
        .agents
        .get(&agent.provider)
        .ok_or_else(|| ProviderChanged(agent.provider.clone()))?;
    if agent
        .command
        .as_ref()
        .is_some_and(|stored| stored.cmd != provider.cmd || stored.hooks != provider.hooks)
    {
        return Err(ProviderChanged(agent.provider.clone()).into());
    }
    let mut store = Store::connect(&paths.state.join("vivarium.sqlite3"))?;
    check_cancelled(token)?;
    let worktree = match &agent.worktree {
        Some(worktree) => {
            backend
                .verify_worktree(
                    &agent.repo,
                    &agent.id,
                    worktree,
                    agent.worktree_setup_required,
                )
                .context("cannot reuse the persisted worktree")?;
            worktree.clone()
        }
        None => backend
            .create_worktree(&agent.repo, &agent.id, &config.worktree.copy_untracked)
            .context("cannot create the worktree")?,
    };
    store.prepare_launch(&agent.id, &worktree)?;
    check_cancelled(token)?;
    let (shim_dir, mut argv) =
        prepare_command(&paths.runtime, &worktree, &agent.id, &config, provider)?;
    check_cancelled(token)?;
    // W-4: provider session handling. Only the providers module talks
    // to adapters. For every shipped adapter (session source
    // Unavailable, resume NotSupported) argv stays exactly the v0.1
    // argv prepared above; the decision is still recorded so the user
    // can see why the restart is a process re-run.
    let adapter = crate::providers::adapter_for(&agent.provider);
    let caller_provided = matches!(
        adapter.session().source,
        vivarium_providers::SessionIdSource::CallerProvided
    );
    type RestartRecordInput = (
        vivarium_providers::RestartKind,
        Option<vivarium_providers::ResumeUnsupported>,
        crate::providers::WorkFileStatus,
        Option<String>,
    );
    let mut restart_record: Option<RestartRecordInput> = None;
    let mut run_session_id: Option<String> = None;
    if let Some(pending) = agent.pending_restart {
        let recorded = store.latest_session_id(&agent.id)?;
        let outcome = crate::providers::resume_outcome(
            adapter.as_ref(),
            &provider.cmd,
            &worktree,
            recorded.as_deref(),
        );
        let crate::providers::RestartDecision {
            kind,
            plan,
            diagnostic,
            work_files,
            rerun_allowed,
        } = crate::providers::decide_restart(
            &outcome,
            recorded.as_deref(),
            pending.work_files,
            crate::providers::RestartPolicy::AllowProcessRerun,
        );
        eprintln!(
            "vivarium: restart {} kind={} work_files={}{}",
            agent.id,
            crate::providers::restart_kind_name(kind),
            work_files.as_str(),
            diagnostic
                .as_ref()
                .map(|diagnostic| format!(" diagnostic={diagnostic}"))
                .unwrap_or_default()
        );
        let mut resumed_session_id = None;
        match kind {
            vivarium_providers::RestartKind::SessionResume => {
                let plan = plan.expect("a session resume carries its plan");
                argv = plan.plan.argv;
                resumed_session_id = recorded.clone();
                run_session_id = recorded;
            }
            vivarium_providers::RestartKind::ProcessRerun => {
                anyhow::ensure!(rerun_allowed, "session resume required but unavailable");
                if caller_provided {
                    match crate::providers::caller_provided_launch(
                        adapter.as_ref(),
                        &provider.cmd,
                        &worktree,
                    ) {
                        Some((built, id)) => {
                            argv = built;
                            run_session_id = Some(id);
                        }
                        None => eprintln!(
                            "vivarium: caller-provided session id unavailable for {}; launching without one",
                            agent.id
                        ),
                    }
                }
            }
        }
        restart_record = Some((kind, diagnostic, work_files, resumed_session_id));
        // W-4: pending_restart is cleared only after the launch is
        // registered (inside the launch closure below), so a launch
        // that fails before registration keeps its resume context.
        check_cancelled(token)?;
    } else if caller_provided {
        match crate::providers::caller_provided_launch(adapter.as_ref(), &provider.cmd, &worktree) {
            Some((built, id)) => {
                argv = built;
                run_session_id = Some(id);
            }
            None => eprintln!(
                "vivarium: caller-provided session id unavailable for {}; launching without one",
                agent.id
            ),
        }
    }
    let (signature, _) = agent_signatures(&agent.repo, &agent.provider, provider)?;
    let binary = binary_identity(&worktree, &provider.cmd);
    let manual_max = matches!(
        agent.resource_sources.memory_max,
        ResourceSource::Cli | ResourceSource::Repo | ResourceSource::Global
    )
    .then_some(agent.memory_max);
    backend
        .launch(
            &Launch {
                id: &agent.id,
                worktree: &worktree,
                argv: &argv,
                shim_dir: &shim_dir,
                limits,
            },
            |record| {
                check_cancelled(token)?;
                anyhow::ensure!(
                    record.agent == agent.id && record.worktree == worktree,
                    "unexpected launch identity"
                );
                store.register_launch(
                    record,
                    &signature,
                    binary.as_ref(),
                    manual_max,
                    backend.platform().capabilities().delegated_memory,
                    backend.platform().memory_events(record),
                )?;
                *persisted = Some(record.clone());
                // The launch is registered: the restart is consumed.
                // Best effort — a clear failure must not fail a launch
                // that already persisted.
                if agent.pending_restart.is_some() {
                    if let Err(err) = store.clear_pending_restart(&agent.id) {
                        eprintln!(
                            "vivarium: cannot clear pending restart for {}: {err:#}",
                            agent.id
                        );
                    }
                }
                // v0.2 Terminal ownership evidence (best effort, never a
                // new refusal): record the boot id and pane cgroup inode
                // the launcher already knows, when they can be read.
                fill_terminal_ownership_identity(&store, record);
                // Hand the persisted launch generation to the platform so
                // the supervisor status file carries the DB generation.
                // The platform slot dir is runtime/p/agent-<id>; a missing
                // dir (non-Linux backends, tests) keeps the slot's own
                // generation and the status file still matches the slot.
                if let Ok(current) = store.agent(&record.agent) {
                    if let Some(seq) = current.launch.map(|launch| launch.seq) {
                        // W-4: persist this launch's session id and
                        // restart decision alongside the launch row.
                        // Best effort, like the ownership evidence above:
                        // a recording failure must not fail a launch that
                        // v0.1 would have completed.
                        if let Some(session_id) = &run_session_id {
                            if let Err(err) =
                                store.record_session_id(seq, &record.agent, session_id)
                            {
                                eprintln!(
                                    "vivarium: cannot record session id for {}: {err:#}",
                                    record.agent
                                );
                            }
                        }
                        if let Some((kind, diagnostic, work_files, resumed)) = &restart_record {
                            if let Err(err) = store.record_restart(
                                seq,
                                &record.agent,
                                *kind,
                                diagnostic.as_ref(),
                                *work_files,
                                resumed.as_deref(),
                            ) {
                                eprintln!(
                                    "vivarium: cannot record restart for {}: {err:#}",
                                    record.agent
                                );
                            }
                        }
                        let slot_dir = paths
                            .runtime
                            .join("p")
                            .join(format!("agent-{}", record.agent));
                        if slot_dir.is_dir() {
                            let _ = std::fs::write(
                                slot_dir.join(vivarium_sys::supervise::GENERATION_HANDOFF),
                                seq.to_string(),
                            );
                        }
                    }
                }
                check_cancelled(token)
            },
        )
        .context("failed to start the agent")?;
    Ok(())
}
