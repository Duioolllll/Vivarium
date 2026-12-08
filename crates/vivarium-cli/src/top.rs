use std::io::{self, IsTerminal};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use crossterm::{event, execute, terminal};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Layout},
    style::{Color, Modifier, Style},
    widgets::{Block, Borders, Paragraph, Row, Table},
    Terminal,
};
use serde_json::json;
use vivarium_core::{AgentState, Metric};
use vivarium_daemon::{AgentView, Client};

const REFRESH: Duration = Duration::from_secs(1);

pub(crate) struct Screen;

impl Screen {
    pub(crate) fn enter() -> Result<Self> {
        terminal::enable_raw_mode()?;
        if let Err(error) = execute!(io::stdout(), terminal::EnterAlternateScreen) {
            Self::restore();
            return Err(error.into());
        }
        Ok(Self)
    }
    pub(crate) fn restore() {
        let _ = terminal::disable_raw_mode();
        let _ = execute!(
            io::stdout(),
            terminal::LeaveAlternateScreen,
            crossterm::cursor::Show
        );
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        Self::restore();
    }
}

pub fn run(client: &mut Client) -> Result<()> {
    if !io::stdout().is_terminal() || !io::stdin().is_terminal() {
        bail!("top needs an interactive terminal");
    }
    let _screen = Screen::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let mut offset = 0usize;
    loop {
        let agents: Vec<AgentView> = client.call("top", json!({}))?;
        offset = offset.min(agents.len().saturating_sub(1));
        let deadline = Instant::now() + REFRESH;
        loop {
            terminal.draw(|frame| {
                let [table, help] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)])
                    .areas(frame.area());
                let rows = agents.iter().skip(offset).map(|agent| {
                    let memory = metric(agent.memory_mb, |mb| format!("{mb} MB"));
                    let cpu = metric(agent.cpu_percent, |cpu| format!("{cpu:.1}%"));
                    let reason = if let Some(position) = agent.gate_position {
                        format!("{} ({position})", agent.reason.as_deref().unwrap_or("gate"))
                    } else {
                        agent.reason.clone().unwrap_or_default()
                    };
                    let color = match agent.state {
                        AgentState::Error | AgentState::Evicted => Color::Red,
                        AgentState::Gated
                        | AgentState::Queued
                        | AgentState::Starting
                        | AgentState::Throttled
                        | AgentState::WaitingInput => Color::Yellow,
                        AgentState::Running => Color::Green,
                        _ => Color::Reset,
                    };
                    Row::new([
                        agent.id.0.clone(),
                        agent.agent.clone(),
                        format!("{:?}", agent.state),
                        memory,
                        cpu,
                        agent.pressure.clone().unwrap_or_else(|| "—".into()),
                        crate::agent_status(agent, &reason),
                    ])
                    .style(Style::default().fg(color))
                });
                let header = Row::new([
                    "ID", "AGENT", "STATE", "MEMORY", "CPU", "PRESSURE", "REASON",
                ])
                .style(Style::default().add_modifier(Modifier::BOLD));
                let table_widget = Table::new(
                    rows,
                    [
                        Constraint::Length(12),
                        Constraint::Length(10),
                        Constraint::Length(12),
                        Constraint::Length(12),
                        Constraint::Length(12),
                        Constraint::Length(10),
                        Constraint::Min(0),
                    ],
                )
                .header(header)
                .block(Block::default().borders(Borders::ALL).title(" vivarium "));
                frame.render_widget(table_widget, table);
                frame.render_widget(Paragraph::new("q quit  ↑↓ scroll"), help);
            })?;
            let wait = deadline.saturating_duration_since(Instant::now());
            if wait.is_zero() || !event::poll(wait)? {
                break;
            }
            if let event::Event::Key(key) = event::read()? {
                match key.code {
                    event::KeyCode::Char('q') | event::KeyCode::Esc => return Ok(()),
                    event::KeyCode::Char('c')
                        if key.modifiers.contains(event::KeyModifiers::CONTROL) =>
                    {
                        return Ok(())
                    }
                    event::KeyCode::Up => offset = offset.saturating_sub(1),
                    event::KeyCode::Down => {
                        offset = (offset + 1).min(agents.len().saturating_sub(1))
                    }
                    _ => {}
                }
            }
        }
    }
}

fn metric<T>(value: Metric<T>, render: impl FnOnce(T) -> String) -> String {
    match value {
        Metric::Value(value) => render(value),
        Metric::Unavailable => "unavailable".into(),
    }
}
