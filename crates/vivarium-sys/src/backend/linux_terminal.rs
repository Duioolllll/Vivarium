//! `TerminalBackend` for Linux (tmux delegation).

use vivarium_core::{Limits, PlatformError};

use crate::ownership;
use crate::tmux;
use crate::unavailable;

use super::{
    identity_of, CreateTerminalRequest, LinuxBackend, ProcessIdentity, TerminalBackend,
    TerminalSessionId,
};

impl TerminalBackend for LinuxBackend {
    fn create_session(
        &self,
        req: &CreateTerminalRequest,
    ) -> Result<TerminalSessionId, PlatformError> {
        // v0.1 terminal creation is inseparable from launch: the pane,
        // its scope and the GO file (cwd/argv) are created together by
        // launch_agent_with_registration, which has no env parameter.
        // Refuse env outright instead of silently dropping it.
        if !req.env.is_empty() {
            return Err(unavailable(
                "terminal session env is not supported by this backend",
            ));
        }
        let record = self.launch_agent_with_registration(
            &req.agent,
            &req.cwd,
            &req.command,
            None,
            &Limits::default(),
            |_| Ok(()),
        )?;
        Ok(TerminalSessionId(record.tmux_session))
    }

    fn capture(&self, session: &TerminalSessionId, lines: usize) -> Result<String, PlatformError> {
        let (dir, slot) = self.find_slot_by_session(&session.0)?;
        let output = tmux::capture(&dir, &slot.pane_id, lines.max(1))?;
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn session_identity(
        &self,
        session: &TerminalSessionId,
    ) -> Result<Option<ProcessIdentity>, PlatformError> {
        let (_, slot) = self.find_slot_by_session(&session.0)?;
        identity_of(slot.record.root_pid)
    }

    fn session_alive(&self, session: &TerminalSessionId) -> bool {
        self.find_slot_by_session(&session.0)
            .is_ok_and(|(_, slot)| ownership::root_live(&slot.record).unwrap_or(false))
    }

    fn destroy_session(&self, session: &TerminalSessionId) -> Result<(), PlatformError> {
        let (dir, slot) = self.find_slot_by_session(&session.0)?;
        let mut command = tmux::command(&dir);
        command.args(["kill-session", "-t", &session.0]);
        let _ = crate::run_bounded(&mut command, crate::TMUX_TIMEOUT);
        let _ = slot;
        Ok(())
    }
}
