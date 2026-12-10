use std::io;
use std::sync::Arc;

use anyhow::{bail, Result};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    widgets::{List, ListState, Paragraph, Wrap},
    Frame, Terminal,
};
use vivarium_core::MIB;

use super::{
    bare_agent, service, start, validate_name, Agent, Draft, Field, Policy, Review, Systemd,
    APPLY_NOTE, DAEMON_NOTE,
};
use crate::top::Screen;

const STEPS: [&str; 5] = [
    "1/5 System",
    "2/5 Agents",
    "3/5 Policy",
    "4/5 Agent config",
    "5/5 Review & finish",
];

#[derive(Clone, Copy)]
enum Dialog {
    Cancel,
    Overwrite,
    Start,
}

enum Target {
    Name,
    Command(String),
    Field(usize, Field),
}

struct Edit {
    target: Target,
    value: String,
}

#[derive(Debug, PartialEq, Eq)]
enum Effect {
    Continue,
    Cancel,
    Save,
    Start,
    Finish,
}

struct Wizard {
    draft: Draft,
    manager_available: bool,
    step: usize,
    row: usize,
    scroll: u16,
    horizontal: u16,
    review: Option<Review>,
    showing_changes: bool,
    dialog: Option<(Dialog, bool)>,
    edit: Option<Edit>,
    error: Option<String>,
    saved: Option<String>,
}

impl Wizard {
    fn new(draft: Draft, manager_available: bool) -> Self {
        Self {
            draft,
            manager_available,
            step: 0,
            row: 0,
            scroll: 0,
            horizontal: 0,
            review: None,
            showing_changes: false,
            dialog: None,
            edit: None,
            error: None,
            saved: None,
        }
    }

    fn settings_rows(&self) -> Vec<(usize, Option<Field>)> {
        let mut rows = Vec::new();
        for (index, agent) in self
            .draft
            .agents
            .iter()
            .enumerate()
            .filter(|(_, agent)| agent.selected)
        {
            rows.push((index, None));
            if agent.advanced {
                rows.extend(Field::ALL.map(|field| (index, Some(field))));
            }
        }
        rows
    }

    fn key(&mut self, key: KeyEvent) -> Effect {
        self.error = None;
        if control_c(key) || (key.code == KeyCode::Char('q') && self.edit.is_none()) {
            self.dialog = Some((Dialog::Cancel, false));
            return Effect::Continue;
        }
        if let Some((dialog, yes)) = &mut self.dialog {
            let answer = match key.code {
                KeyCode::Esc | KeyCode::Backspace | KeyCode::Char('n') => Some(false),
                KeyCode::Char('y') => Some(true),
                KeyCode::Enter => Some(*yes),
                KeyCode::Left
                | KeyCode::Right
                | KeyCode::Up
                | KeyCode::Down
                | KeyCode::Tab
                | KeyCode::Char(' ') => {
                    *yes = !*yes;
                    None
                }
                _ => None,
            };
            if let Some(answer) = answer {
                let effect = match (*dialog, answer) {
                    (Dialog::Cancel, true) if self.saved.is_some() => Effect::Finish,
                    (Dialog::Cancel, true) => Effect::Cancel,
                    (Dialog::Cancel, false) if self.saved.is_some() => {
                        self.dialog = Some((Dialog::Start, false));
                        return Effect::Continue;
                    }
                    (Dialog::Overwrite, true) => Effect::Save,
                    (Dialog::Start, true) => Effect::Start,
                    (Dialog::Start, false) => Effect::Finish,
                    _ => Effect::Continue,
                };
                self.dialog = None;
                return effect;
            }
            return Effect::Continue;
        }
        if self.edit.is_some() {
            self.edit_key(key);
            return Effect::Continue;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Backspace if self.step > 0 => {
                self.step -= 1;
                self.reset_position();
            }
            KeyCode::Esc => self.dialog = Some((Dialog::Cancel, false)),
            KeyCode::Enter => return self.advance(),
            KeyCode::Char(' ') => self.toggle(),
            KeyCode::Down | KeyCode::Char('j') => self.move_down(),
            KeyCode::Up | KeyCode::Char('k') => self.move_up(),
            KeyCode::Tab if self.step == 4 => {
                self.showing_changes = !self.showing_changes;
                self.scroll = 0;
                self.horizontal = 0;
            }
            KeyCode::Tab => {
                let count = self.row_count();
                if count > 0 {
                    self.row = (self.row + 1) % count;
                    if self.step == 2 {
                        self.draft.policy = Policy::ALL[self.row];
                    }
                }
            }
            KeyCode::Left if self.step == 4 => self.horizontal = self.horizontal.saturating_sub(8),
            KeyCode::Right if self.step == 4 && !self.showing_changes => {
                let width = self.review.as_ref().map_or(0, |review| {
                    review.contents.lines().map(str::len).max().unwrap_or(0)
                });
                self.horizontal = self
                    .horizontal
                    .saturating_add(8)
                    .min(u16::try_from(width).unwrap_or(u16::MAX));
            }
            _ => {}
        }
        Effect::Continue
    }

    fn reset_position(&mut self) {
        self.row = if self.step == 2 {
            Policy::ALL
                .iter()
                .position(|policy| *policy == self.draft.policy)
                .unwrap_or(0)
        } else {
            0
        };
        self.scroll = 0;
        self.horizontal = 0;
    }

    fn row_count(&self) -> usize {
        match self.step {
            1 => self.draft.agents.len() + 1,
            2 => Policy::ALL.len(),
            3 => self.settings_rows().len(),
            _ => 0,
        }
    }

    fn move_down(&mut self) {
        if matches!(self.step, 0 | 4) {
            let count = if self.step == 0 {
                self.system_text().lines().count()
            } else {
                self.review.as_ref().map_or(0, |review| {
                    if self.showing_changes {
                        review.changes.len() + 1
                    } else {
                        review.contents.lines().count()
                    }
                })
            };
            self.scroll = self
                .scroll
                .saturating_add(1)
                .min(u16::try_from(count.saturating_sub(1)).unwrap_or(u16::MAX));
        } else {
            self.row = (self.row + 1).min(self.row_count().saturating_sub(1));
            if self.step == 2 {
                self.draft.policy = Policy::ALL[self.row];
            }
        }
    }

    fn move_up(&mut self) {
        self.scroll = self.scroll.saturating_sub(1);
        self.row = self.row.saturating_sub(1);
        if self.step == 2 {
            self.draft.policy = Policy::ALL[self.row];
        }
    }

    fn advance(&mut self) -> Effect {
        if self.step == 4 {
            let unchanged = self.review.as_ref().is_some_and(|review| {
                self.draft.original.as_deref() == Some(review.contents.as_str())
            });
            if self.draft.original.is_some() && !unchanged {
                self.showing_changes = true;
                self.scroll = 0;
                self.dialog = Some((Dialog::Overwrite, false));
                return Effect::Continue;
            }
            return Effect::Save;
        }
        if self.step == 3 {
            match self.draft.review() {
                Ok(review) => self.review = Some(review),
                Err(error) => {
                    self.error = Some(error.to_string());
                    return Effect::Continue;
                }
            }
        }
        self.step += 1;
        self.reset_position();
        Effect::Continue
    }

    fn toggle(&mut self) {
        match self.step {
            1 => {
                if let Some(agent) = self.draft.agents.get_mut(self.row) {
                    agent.selected = !agent.selected;
                } else {
                    self.edit = Some(Edit {
                        target: Target::Name,
                        value: String::new(),
                    });
                }
            }
            3 => {
                if let Some((index, field)) = self.settings_rows().get(self.row).copied() {
                    let agent = &mut self.draft.agents[index];
                    if let Some(field) = field {
                        self.edit = Some(Edit {
                            target: Target::Field(index, field),
                            value: agent.fields[field as usize].clone(),
                        });
                    } else {
                        agent.advanced = !agent.advanced;
                    }
                }
            }
            _ => {}
        }
    }

    fn edit_key(&mut self, key: KeyEvent) {
        let Some(mut edit) = self.edit.take() else {
            return;
        };
        match key.code {
            KeyCode::Esc => return,
            KeyCode::Backspace => {
                edit.value.pop();
            }
            KeyCode::Delete => edit.value.clear(),
            KeyCode::Char(ch)
                if !ch.is_control()
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                edit.value.push(ch);
            }
            KeyCode::Enter => match self.apply_edit(&edit) {
                Ok(()) => return,
                Err(error) => self.error = Some(error.to_string()),
            },
            _ => {}
        }
        self.edit = Some(edit);
    }

    fn apply_edit(&mut self, edit: &Edit) -> Result<()> {
        let value = edit.value.trim();
        match &edit.target {
            Target::Name => {
                validate_name(value)?;
                if self.draft.agents.iter().any(|agent| agent.name == value) {
                    bail!("that agent name already exists");
                }
                self.edit = Some(Edit {
                    target: Target::Command(value.into()),
                    value: String::new(),
                });
            }
            Target::Command(name) => {
                if value.is_empty() {
                    bail!("enter an executable name or path");
                }
                let path = std::env::var_os("PATH").unwrap_or_default();
                let detected = super::detect::executable(value.as_ref(), &path);
                self.draft
                    .agents
                    .push(Agent::new(name.clone(), bare_agent(value), detected, true));
            }
            Target::Field(index, field) => {
                let agent = &mut self.draft.agents[*index];
                let previous = std::mem::replace(&mut agent.fields[*field as usize], value.into());
                let validation = agent.config().and_then(|config| {
                    if let (Some(reserve), Some(max)) =
                        (config.memory_reserve_mb, config.memory_max_mb)
                    {
                        let reserve = self.draft.config.admission.floor_bytes(reserve * MIB);
                        if reserve > max * MIB {
                            bail!("memory max must cover the configured memory reserve");
                        }
                    }
                    Ok(())
                });
                if validation.is_err() {
                    agent.fields[*field as usize] = previous;
                }
                validation?;
            }
        }
        Ok(())
    }

    fn system_text(&self) -> String {
        let system = &self.draft.system;
        let memory = system.memory.map_or_else(
            || "RAM and swap unavailable".into(),
            |mem| {
                format!(
                    "RAM: {} MiB total, {} MiB available\nSwap: {} MiB total, {} MiB free",
                    mem.total / MIB,
                    mem.available / MIB,
                    mem.swap_total / MIB,
                    mem.swap_free / MIB
                )
            },
        );
        let caps = &system.doctor.caps;
        format!(
            "{} · WSL {}\n{memory}\n{} available CPU cores\nCgroup v2 {}\nDelegated (memory/pids/cpu/io) {}/{}/{}/{}\nPSI {}\nmemory.reclaim {}\nGit {} · tmux {}\nSystemd user manager {}\nDaemon socket {}",
            system.os, system.wsl.as_deref().unwrap_or("no"), system.cores,
            available(caps.cgroup2), caps.delegated_memory, caps.delegated_pids,
            caps.delegated_cpu, caps.delegated_io, available(caps.psi), available(caps.memory_reclaim),
            available(system.doctor.git), available(system.doctor.tmux),
            available(self.manager_available), available(system.doctor.socket == Some(true)),
        )
    }

    fn render(&self, frame: &mut Frame) {
        let [title, content, status, help] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(if self.error.is_some() {
                5
            } else if self.dialog.is_some() {
                3
            } else {
                0
            }),
            Constraint::Length(2),
        ])
        .areas(frame.area());
        frame.render_widget(
            Paragraph::new(STEPS[self.step]).style(Style::new().add_modifier(Modifier::BOLD)),
            title,
        );
        if let Some(saved) = &self.saved {
            wrapped(frame, saved.as_str(), content);
        } else if let Some(edit) = &self.edit {
            let (label, hint) = match edit.target {
                Target::Name => (
                    "Custom agent name",
                    "Use letters, digits, hyphens or underscores.",
                ),
                Target::Command(_) => ("Command", "Enter an executable name or path."),
                Target::Field(_, field) => (field.key(), field.hint()),
            };
            wrapped(
                frame,
                format!("{label}\n{hint}\n\n> {}▏", edit.value),
                content,
            );
        } else {
            self.render_step(frame, content);
        }
        if let Some((dialog, confirm)) = self.dialog {
            let question = match dialog {
                Dialog::Cancel if self.saved.is_some() => "Finish without starting the daemon?",
                Dialog::Cancel => "Cancel onboarding?",
                Dialog::Overwrite => "Replace the global config and save a backup?",
                Dialog::Start => "Start with the systemd user service?",
            };
            let options = if confirm {
                " No   [Yes]"
            } else {
                "[No]   Yes "
            };
            wrapped(frame, format!("{question}\n{options}"), status);
        } else if let Some(error) = &self.error {
            wrapped(frame, error.as_str(), status);
        }
        let instructions = if self.dialog.is_some() {
            "←/→ select  Enter confirm  y/n"
        } else if self.edit.is_some() {
            "Enter accept  Esc discard\nDelete clear  Ctrl-C cancel"
        } else {
            match self.step {
                1 | 3 => "↑/↓ Tab move  Space select/edit\nEnter next  Esc back  q cancel",
                4 => "↑/↓ ←/→ scroll  Tab preview/changes\nEnter save  Esc back  q cancel",
                _ => "↑/↓ scroll/select  Enter next\nEsc back  q cancel",
            }
        };
        wrapped(frame, instructions, help);
    }

    fn render_step(&self, frame: &mut Frame, area: Rect) {
        match self.step {
            0 => frame.render_widget(
                Paragraph::new(self.system_text())
                    .wrap(Wrap { trim: true })
                    .scroll((self.scroll, 0)),
                area,
            ),
            1 => {
                let [note, list_area] =
                    Layout::vertical([Constraint::Length(2), Constraint::Min(1)]).areas(area);
                wrapped(
                    frame,
                    "Select CLIs to configure. Other existing entries are kept.",
                    note,
                );
                let agents = self.draft.agents.iter().map(|agent| {
                    let mark = if agent.selected { "x" } else { " " };
                    let label = super::detect::tools()
                        .iter()
                        .find(|(name, _)| *name == agent.name)
                        .map_or(agent.name.as_str(), |(_, label)| *label);
                    let flag = if agent.detected {
                        "on PATH"
                    } else {
                        "unavailable"
                    };
                    format!("[{mark}] {label} · {flag}")
                });
                list(
                    frame,
                    list_area,
                    agents.chain(["Add a custom CLI".into()]),
                    self.row,
                );
            }
            2 => {
                let [choices, numbers] =
                    Layout::vertical([Constraint::Length(3), Constraint::Min(1)]).areas(area);
                list(
                    frame,
                    choices,
                    Policy::ALL.into_iter().map(|policy| {
                        if policy == self.draft.recommendation.0 {
                            format!("{} (recommended)", policy.label())
                        } else {
                            policy.label().into()
                        }
                    }),
                    self.row,
                );
                let limits = self.draft.limits();
                wrapped(frame, format!(
                    "Headroom {:.0}% · {} MiB reserved\n{} build tokens · Cap {} agents\nMemory limit {:.1}× estimate\n{} MiB free · {} MiB/agent\n{}",
                    limits.headroom * 100.0, limits.reserve / MIB, limits.tokens, limits.max_agents,
                    limits.hard_limit_factor, self.draft.machine.available / MIB, limits.estimate / MIB,
                    self.draft.recommendation.1,
                ), numbers);
            }
            3 => {
                let rows = self.settings_rows();
                if rows.is_empty() {
                    wrapped(frame, "No agents selected.", area);
                } else {
                    list(
                        frame,
                        area,
                        rows.into_iter().map(|(index, field)| {
                            let agent = &self.draft.agents[index];
                            if let Some(field) = field {
                                let value = &agent.fields[field as usize];
                                let value = if value.is_empty() { "automatic" } else { value };
                                format!("  {} = {value}", field.key())
                            } else {
                                let mode = if agent.advanced {
                                    "Advanced"
                                } else {
                                    "Automatic"
                                };
                                format!("{}  {mode}", agent.name)
                            }
                        }),
                        self.row,
                    );
                }
            }
            _ => {
                let Some(review) = &self.review else {
                    return;
                };
                let [summary, preview] = Layout::vertical([
                    Constraint::Length(if self.dialog.is_some() { 0 } else { 5 }),
                    Constraint::Min(1),
                ])
                .areas(area);
                wrapped(
                    frame,
                    format!(
                        "Estimated agents now: {}\n{APPLY_NOTE}\n{DAEMON_NOTE}",
                        self.draft.limits().estimated_agents
                    ),
                    summary,
                );
                let changes = if review.changes.is_empty() {
                    "No managed key changes.".into()
                } else {
                    review.changes.join("\n")
                };
                let text = if self.showing_changes {
                    Paragraph::new(format!("Changed keys\n{changes}"))
                        .wrap(Wrap { trim: true })
                        .scroll((self.scroll, 0))
                } else {
                    Paragraph::new(review.contents.as_str()).scroll((self.scroll, self.horizontal))
                };
                frame.render_widget(text, preview);
            }
        }
    }
}

fn available(value: bool) -> &'static str {
    if value {
        "available"
    } else {
        "unavailable"
    }
}

fn wrapped<'a>(frame: &mut Frame, text: impl Into<ratatui::text::Text<'a>>, area: Rect) {
    frame.render_widget(Paragraph::new(text).wrap(Wrap { trim: true }), area);
}

fn list(frame: &mut Frame, area: Rect, rows: impl IntoIterator<Item = String>, selected: usize) {
    let mut state = ListState::default().with_selected(Some(selected));
    let items = List::new(rows).highlight_style(Style::new().add_modifier(Modifier::REVERSED));
    frame.render_stateful_widget(items, area, &mut state);
}

fn control_c(key: KeyEvent) -> bool {
    key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL)
}

fn keypress() -> Result<Option<KeyEvent>> {
    Ok(match event::read()? {
        Event::Key(key) if key.kind != KeyEventKind::Release => Some(key),
        _ => None,
    })
}

type Tui = Terminal<CrosstermBackend<io::Stdout>>;

pub(super) fn run(draft: Draft, manager: &Systemd, manager_available: bool) -> Result<i32> {
    let previous = Arc::new(std::panic::take_hook());
    let hook = Arc::clone(&previous);
    std::panic::set_hook(Box::new(move |info| {
        Screen::restore();
        hook(info);
    }));
    let outcome = session(draft, manager, manager_available);
    std::panic::set_hook(Box::new(move |info| previous(info)));
    let (code, message) = outcome?;
    println!("{message}");
    Ok(code)
}

fn session(draft: Draft, manager: &Systemd, manager_available: bool) -> Result<(i32, String)> {
    let _screen = Screen::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let mut wizard = Wizard::new(draft, manager_available);
    loop {
        terminal.draw(|frame| wizard.render(frame))?;
        let Some(key) = keypress()? else {
            continue;
        };
        match wizard.key(key) {
            Effect::Continue => {}
            Effect::Cancel => return Ok((0, "Onboarding cancelled.".into())),
            Effect::Save => {
                let review = wizard
                    .review
                    .as_ref()
                    .expect("the review step validated the config");
                match wizard.draft.save(review) {
                    Ok(message) => {
                        wizard.saved = Some(format!("{message}\n{APPLY_NOTE}\n{DAEMON_NOTE}"))
                    }
                    Err(error) => {
                        wizard.error = Some(format!("{error:#}"));
                        continue;
                    }
                }
                if manager_available {
                    wizard.dialog = Some((Dialog::Start, false));
                } else {
                    return Ok((0, finish(&wizard)));
                }
            }
            Effect::Finish => return Ok((0, finish(&wizard))),
            Effect::Start => {
                let terminal = std::cell::RefCell::new(&mut terminal);
                let result = start(
                    manager,
                    |original| confirm_unit(&mut terminal.borrow_mut(), original),
                    || cancel_start(&mut terminal.borrow_mut()),
                );
                let mut message = wizard.saved.take().unwrap_or_default();
                match result {
                    Ok(report) => {
                        message.push('\n');
                        message.push_str(&report);
                        return Ok((0, message));
                    }
                    Err(error) => return Ok((1, format!("{message}\n{error:#}"))),
                }
            }
        }
    }
}

fn finish(wizard: &Wizard) -> String {
    let message = wizard.saved.as_deref().unwrap_or_default();
    if wizard.draft.system.doctor.socket == Some(true) {
        message.into()
    } else {
        format!("{message}\n{}", service::MANUAL)
    }
}

fn confirm_unit(terminal: &mut Tui, original: &str) -> Result<bool> {
    let diff = unit_diff(original);
    let mut scroll = 0u16;
    let mut column = 0u16;
    loop {
        terminal.draw(|frame| {
            let [diff_area, prompt] = Layout::vertical([Constraint::Min(1), Constraint::Length(3)])
                .areas(frame.area());
            frame.render_widget(Paragraph::new(diff.as_str()).scroll((scroll, column)), diff_area);
            wrapped(
                frame,
                "Replace the existing vivarium.service and save a backup? [y/N]\n↑/↓ ←/→ scroll   q cancel setup",
                prompt,
            );
        })?;
        let Some(key) = keypress()? else { continue };
        if control_c(key) || key.code == KeyCode::Char('q') {
            bail!("daemon setup cancelled");
        }
        match key.code {
            KeyCode::Char('y' | 'Y') => return Ok(true),
            KeyCode::Char('n' | 'N') | KeyCode::Enter | KeyCode::Esc => return Ok(false),
            KeyCode::Up => scroll = scroll.saturating_sub(1),
            KeyCode::Down => scroll = scroll.saturating_add(1),
            KeyCode::Left => column = column.saturating_sub(1),
            KeyCode::Right => column = column.saturating_add(1),
            _ => {}
        }
    }
}

fn unit_diff(original: &str) -> String {
    let mut diff = String::from("--- Existing vivarium.service\n+++ Bundled vivarium.service\n");
    for (marker, unit) in [('-', original), ('+', service::UNIT_TEXT)] {
        for line in unit.lines() {
            diff.push(marker);
            for character in line.chars() {
                if character.is_control() {
                    diff.extend(character.escape_default());
                } else {
                    diff.push(character);
                }
            }
            diff.push('\n');
        }
        if !unit.ends_with('\n') {
            diff.push_str("\\ No newline at end of file\n");
        }
    }
    diff
}

fn cancel_start(terminal: &mut Tui) -> Result<bool> {
    // During a bounded systemctl call, the terminal queues keypresses in raw mode.
    for _ in 0..32 {
        if !event::poll(std::time::Duration::ZERO)? {
            break;
        }
        let Some(key) = keypress()? else {
            continue;
        };
        if key.code == KeyCode::Char('q') || control_c(key) {
            loop {
                terminal.draw(|frame| {
                    wrapped(
                        frame,
                        "Cancel daemon setup and restore the service? [y/N]",
                        frame.area(),
                    )
                })?;
                if let Some(key) = keypress()? {
                    match key.code {
                        KeyCode::Char('y') => return Ok(true),
                        KeyCode::Char('n') | KeyCode::Enter | KeyCode::Esc => return Ok(false),
                        _ => {}
                    }
                }
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::init::policy::Machine;
    use crate::linux::DoctorReport;
    use ratatui::backend::TestBackend;
    use toml::Table;
    use vivarium_core::{config::Config, PlatformError};

    fn wizard() -> Wizard {
        let system = super::super::detect::System {
            os: "Test Linux".into(),
            wsl: None,
            memory: None,
            cores: 4,
            doctor: DoctorReport {
                caps: Default::default(),
                admission_memory: Err(PlatformError::Unavailable("test".into()).into()),
                min_available_bytes: None,
                git: false,
                tmux: false,
                repo: false,
                socket: None,
                daemon_verified: false,
                degraded_agents: Vec::new(),
            },
        };
        Wizard::new(
            Draft {
                system,
                machine: Machine {
                    total: 8_000_000_000,
                    available: 6_000_000_000,
                    swap: 0,
                    cores: 4,
                },
                path: "vivarium.toml".into(),
                original: None,
                table: Table::new(),
                config: Config::default(),
                agents: vec![Agent::new("codex".into(), bare_agent("codex"), true, true)],
                policy: Policy::Balanced,
                recommendation: (Policy::Conservative, "Small host."),
            },
            false,
        )
    }

    fn press(wizard: &mut Wizard, code: KeyCode) -> Effect {
        wizard.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn navigates_validates_custom_and_advanced_fields_and_confirms_cancel() {
        let mut state = wizard();
        press(&mut state, KeyCode::Enter);
        assert_eq!(state.step, 1);
        press(&mut state, KeyCode::Tab);
        press(&mut state, KeyCode::Char(' '));
        press(&mut state, KeyCode::Enter);
        assert!(state.error.is_some());
        state.edit.as_mut().unwrap().value = "custom".into();
        press(&mut state, KeyCode::Enter);
        state.edit.as_mut().unwrap().value = "/bin/true".into();
        press(&mut state, KeyCode::Enter);
        assert_eq!(state.draft.agents[1].cmd, "/bin/true");
        press(&mut state, KeyCode::Enter);
        assert_eq!(state.step, 2);
        press(&mut state, KeyCode::Down);
        assert_eq!(state.draft.policy, Policy::Performance);
        press(&mut state, KeyCode::Enter);
        press(&mut state, KeyCode::Char(' '));
        press(&mut state, KeyCode::Down);
        press(&mut state, KeyCode::Char(' '));
        state.edit.as_mut().unwrap().value = "0".into();
        press(&mut state, KeyCode::Enter);
        assert!(state.error.is_some());
        state.edit.as_mut().unwrap().value = "2GiB".into();
        press(&mut state, KeyCode::Enter);
        press(&mut state, KeyCode::Enter);
        assert!(state
            .review
            .as_ref()
            .unwrap()
            .contents
            .contains("memory_reserve_mb = 2048"));
        assert_eq!(state.step, 4);
        press(&mut state, KeyCode::Backspace);
        assert_eq!(state.step, 3);
        press(&mut state, KeyCode::Char('q'));
        assert_eq!(press(&mut state, KeyCode::Enter), Effect::Continue);
        press(&mut state, KeyCode::Char('q'));
        assert_eq!(press(&mut state, KeyCode::Char('y')), Effect::Cancel);
    }

    #[test]
    fn renders_each_step_at_small_and_large_sizes() {
        let mut wizard = wizard();
        for (width, height) in [(40, 12), (120, 40)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            wizard.step = 0;
            for title in STEPS {
                terminal.draw(|frame| wizard.render(frame)).unwrap();
                let line: String = terminal
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .take(width.into())
                    .map(|cell| cell.symbol())
                    .collect();
                assert!(line.starts_with(title), "{line:?}");
                if wizard.step < 4 {
                    press(&mut wizard, KeyCode::Enter);
                }
            }
        }
    }

    #[test]
    fn overwrite_requires_explicit_confirmation() {
        let mut wizard = wizard();
        wizard.draft.original = Some(String::new());
        for _ in 0..4 {
            press(&mut wizard, KeyCode::Enter);
        }
        assert_eq!(press(&mut wizard, KeyCode::Enter), Effect::Continue);
        assert!(wizard.showing_changes);
        assert_eq!(press(&mut wizard, KeyCode::Enter), Effect::Continue);
        press(&mut wizard, KeyCode::Enter);
        assert_eq!(press(&mut wizard, KeyCode::Char('y')), Effect::Save);
    }

    #[test]
    fn rerun_keeps_the_sized_cap_when_free_memory_fluctuates() {
        let mut wizard = wizard();
        let draft = &mut wizard.draft;
        let first = draft.review().unwrap().contents;
        let cap = draft.limits().max_agents;
        draft.config = Config::from_toml(Some(&first), None).unwrap();
        draft.table = toml::from_str(&first).unwrap();
        draft.original = Some(first.clone());
        draft.machine.available = 100_000_000;
        assert_eq!(draft.limits().max_agents, cap);
        assert_eq!(draft.limits().estimated_agents, 0);
        assert_eq!(draft.review().unwrap().contents, first);
    }
}
