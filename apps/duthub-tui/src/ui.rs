//! Pure `ratatui` layout and rendering for `duthub-tui`.

use duthub_remote::ConnectionState;
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};

use crate::app::TuiState;

/// Render the full TUI frame from immutable [`TuiState`].
pub fn render(frame: &mut Frame<'_>, state: &TuiState) {
    let area = frame.area();
    let has_alert = !state.alerts.is_empty();

    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints(if has_alert {
            vec![
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Min(3),
                Constraint::Length(1),
            ]
        } else {
            vec![
                Constraint::Length(1),
                Constraint::Length(0),
                Constraint::Min(3),
                Constraint::Length(1),
            ]
        })
        .split(area);

    render_top_bar(frame, vertical[0], state);
    if has_alert {
        render_alert_bar(frame, vertical[1], state);
    }
    render_body(frame, vertical[2], state);
    render_footer(frame, vertical[3], state);

    if state.show_help {
        render_help_overlay(frame, area);
    }
}

fn render_top_bar(frame: &mut Frame<'_>, area: Rect, state: &TuiState) {
    let (badge, badge_color) = match &state.connection {
        ConnectionState::Live { .. } => (" LIVE ", Color::Green),
        ConnectionState::Connecting => (" CONN ", Color::Yellow),
        ConnectionState::Stale { .. } => (" STALE ", Color::Red),
        ConnectionState::NeedsAuth { .. } => (" AUTH ", Color::Magenta),
        ConnectionState::HostKeyRejected { .. } => (" KEY! ", Color::Red),
        ConnectionState::Disconnected | _ => (" OFF ", Color::DarkGray),
    };

    let host_meta = state.host.as_ref().map_or_else(String::new, |h| {
        let lan = h
            .lan_ip
            .as_deref()
            .map_or_else(String::new, |ip| format!(" ({ip})"));
        format!(" [{}/{} {}{lan}]", h.os, h.arch, h.hostname)
    });

    let open_count = state.duts.iter().filter(|d| d.open).count();
    let line = Line::from(vec![
        Span::styled(
            badge,
            Style::default()
                .fg(Color::Black)
                .bg(badge_color)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            format!("duthub-tui :: {}{host_meta}", state.target_label),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(
            "  |  DUTs: {}  Open: {}  Alerts: {}",
            state.duts.len(),
            open_count,
            state.alerts.len()
        )),
    ]);
    frame.render_widget(
        Paragraph::new(line).style(Style::default().bg(Color::DarkGray).fg(Color::White)),
        area,
    );
}

fn render_alert_bar(frame: &mut Frame<'_>, area: Rect, state: &TuiState) {
    let text = state.alerts.last().map_or_else(String::new, |item| {
        format!(
            " ALERT ({}): {}  [Ctrl+B a to ack]",
            state.alerts.len(),
            TuiState::format_alert(item)
        )
    });
    frame.render_widget(
        Paragraph::new(text).style(
            Style::default()
                .bg(Color::Red)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        area,
    );
}

fn render_body(frame: &mut Frame<'_>, area: Rect, state: &TuiState) {
    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(28), Constraint::Min(20)])
        .split(area);

    render_sidebar(frame, chunks[0], state);
    render_terminal(frame, chunks[1], state);
}

fn render_sidebar(frame: &mut Frame<'_>, area: Rect, state: &TuiState) {
    let items: Vec<ListItem<'_>> = if state.duts.is_empty() {
        vec![ListItem::new(Line::styled(
            "  (no DUTs configured)",
            Style::default().fg(Color::DarkGray),
        ))]
    } else {
        state
            .duts
            .iter()
            .map(|dut| {
                let locked = state.dut_needs_inspection(&dut.id);
                let dot = if locked {
                    "! "
                } else if dut.open {
                    "● "
                } else {
                    "○ "
                };
                let dot_style = if locked {
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
                } else if dut.open {
                    Style::default().fg(Color::Green)
                } else {
                    Style::default().fg(Color::DarkGray)
                };
                let suffix = if locked { " [LOCKED]" } else { "" };
                ListItem::new(vec![
                    Line::from(vec![
                        Span::styled(dot, dot_style),
                        Span::styled(
                            format!("{}{suffix}", dut.name),
                            Style::default().add_modifier(Modifier::BOLD),
                        ),
                    ]),
                    Line::styled(
                        format!("  {} @ {}", dut.port, dut.baud),
                        Style::default().fg(Color::Gray),
                    ),
                ])
            })
            .collect()
    };

    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" DUT Nodes ")
                .border_style(Style::default().fg(Color::Cyan)),
        )
        .highlight_style(
            Style::default()
                .bg(Color::Blue)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        );

    let mut list_state = ListState::default();
    if !state.duts.is_empty() {
        list_state.select(Some(state.selected));
    }
    frame.render_stateful_widget(list, area, &mut list_state);
}

fn render_terminal(frame: &mut Frame<'_>, area: Rect, state: &TuiState) {
    let locked = state.selected_needs_inspection();
    let title = state.selected_dut().map_or_else(
        || " Serial Console ".to_owned(),
        |dut| {
            if locked {
                format!(
                    " {} ({} @ {}, seq {}) [NEEDS INSPECTION - WRITES BLOCKED · Ctrl+B s recover] ",
                    dut.name, dut.port, dut.baud, state.screen_seq
                )
            } else {
                format!(
                    " {} ({} @ {}, seq {}) ",
                    dut.name, dut.port, dut.baud, state.screen_seq
                )
            }
        },
    );

    let border_color = if locked {
        Color::Red
    } else {
        match &state.connection {
            ConnectionState::Live { .. } => Color::Green,
            ConnectionState::Stale { .. } | ConnectionState::HostKeyRejected { .. } => Color::Red,
            _ => Color::Yellow,
        }
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .border_style(Style::default().fg(border_color));

    let lines: Vec<Line<'_>> = if let Some(screen) = &state.screen_text {
        if screen.trim().is_empty() {
            vec![Line::styled(
                "(session open — waiting for serial output)",
                Style::default().fg(Color::DarkGray),
            )]
        } else {
            screen.lines().map(|l| Line::raw(l.to_owned())).collect()
        }
    } else if let Some(dut) = state.selected_dut() {
        if dut.open {
            vec![Line::styled(
                "Loading screen snapshot from duthubd...",
                Style::default().fg(Color::DarkGray),
            )]
        } else {
            vec![
                Line::raw(""),
                Line::styled(
                    format!("DUT '{}' is currently closed.", dut.name),
                    Style::default().fg(Color::Yellow),
                ),
                Line::styled(
                    "Press Ctrl+B o to open the serial session on duthubd.",
                    Style::default().fg(Color::Gray),
                ),
            ]
        }
    } else {
        vec![Line::styled(
            "No DUT selected. Configure a DUT via Duthub desktop or config.save_duts.",
            Style::default().fg(Color::DarkGray),
        )]
    };

    let para = Paragraph::new(lines)
        .block(block)
        .style(if state.is_stale() {
            Style::default().fg(Color::DarkGray)
        } else {
            Style::default()
        });
    frame.render_widget(para, area);
}

fn render_footer(frame: &mut Frame<'_>, area: Rect, state: &TuiState) {
    let text = if state.prefix_armed {
        format!(" [PREFIX] {}", state.status_line)
    } else {
        format!(
            " {}  |  Ctrl+B: [n/p] DUT  [o/c] open/close  [r] reboot  [s] recover  [a] ack  [q] detach  [?] help",
            state.status_line
        )
    };
    frame.render_widget(
        Paragraph::new(text).style(Style::default().bg(Color::Black).fg(Color::Gray)),
        area,
    );
}

fn render_help_overlay(frame: &mut Frame<'_>, area: Rect) {
    let w = area.width.min(62);
    let h = area.height.min(13);
    let popup = Rect {
        x: area.x + (area.width.saturating_sub(w)) / 2,
        y: area.y + (area.height.saturating_sub(h)) / 2,
        width: w,
        height: h,
    };
    frame.render_widget(Clear, popup);
    let help_lines = vec![
        Line::styled(
            "duthub-tui Prefix Commands (Ctrl+B)",
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Line::raw(""),
        Line::raw("  Ctrl+B n / p      Switch to next / previous DUT"),
        Line::raw("  Ctrl+B o / c      Open / close selected DUT session"),
        Line::raw("  Ctrl+B r          Run DutNode reboot recipe"),
        Line::raw("  Ctrl+B s          Mark safe & recover inspection lock"),
        Line::raw("  Ctrl+B a          Acknowledge latest pending alert"),
        Line::raw("  Ctrl+B q          Detach (daemon stays running)"),
        Line::raw("  Ctrl+B Ctrl+B     Send literal 0x02 to DUT"),
        Line::raw(""),
        Line::styled(
            "Press Esc or ? to close",
            Style::default().fg(Color::Yellow),
        ),
    ];
    let widget = Paragraph::new(help_lines).wrap(Wrap { trim: false }).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Help ")
            .border_style(Style::default().fg(Color::Yellow)),
    );
    frame.render_widget(widget, popup);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::DutRow;
    use duthub_proto::dto::HostRuntimeInfoDto;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    #[test]
    fn renders_sidebar_terminal_and_top_status_bar() {
        let host = HostRuntimeInfoDto {
            os: "linux".into(),
            arch: "aarch64".into(),
            hostname: "myd-lr3576".into(),
            version: "0.2.0".into(),
            epoch: 1,
            lan_ip: Some("192.168.1.105".into()),
            workdir: None,
        };
        let mut state = TuiState::new("linaro@192.168.1.105");
        state.connection = ConnectionState::Live {
            epoch: 1,
            host: Some(host.clone()),
        };
        state.host = Some(host);
        state.duts = vec![DutRow {
            id: "board-a".into(),
            name: "RK3576 Board".into(),
            port: "/dev/ttyUSB0".into(),
            baud: 115_200,
            open: true,
            source: "device".into(),
        }];
        state.screen_text = Some("root@board:~# uname -a\nLinux rk3576".into());
        state.status_line = "Connected".into();

        let backend = TestBackend::new(100, 24);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal.draw(|f| render(f, &state)).expect("draw");

        let buf = terminal.backend().buffer();
        let all_text: String = (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all_text.contains("LIVE"), "missing LIVE badge:\n{all_text}");
        assert!(
            all_text.contains("linaro@192.168.1.105"),
            "missing target label:\n{all_text}"
        );
        assert!(
            all_text.contains("RK3576 Board"),
            "missing DUT name:\n{all_text}"
        );
        assert!(
            all_text.contains("root@board:~#"),
            "missing screen text:\n{all_text}"
        );
    }

    #[test]
    fn renders_needs_inspection_lock_indicator_in_title_and_sidebar() {
        let mut state = TuiState::new("local");
        state.connection = ConnectionState::Live {
            epoch: 1,
            host: None,
        };
        state.duts = vec![DutRow {
            id: "board-lock".into(),
            name: "RK3588".into(),
            port: "COM3".into(),
            baud: 1_500_000,
            open: true,
            source: "device".into(),
        }];
        state.leases.insert(
            "board-lock".into(),
            duthub_proto::dto::LeaseStatusDto {
                dut_id: "board-lock".into(),
                phase: "needs_inspection".into(),
                holder: None,
                session_name: None,
                manual_control: false,
                occupied_secs: None,
                remaining_secs: None,
                generation: 4,
                queue_len: 0,
                protected_op: None,
                inspection_op: Some("flash_update".into()),
            },
        );
        state.screen_text = Some("root@debian:/#".into());

        let backend = TestBackend::new(120, 20);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal.draw(|f| render(f, &state)).expect("draw");
        let buf = terminal.backend().buffer();
        let all_text: String = (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all_text.contains("[LOCKED]"), "{all_text}");
        assert!(all_text.contains("NEEDS INSPECTION"), "{all_text}");
        assert!(all_text.contains("Ctrl+B s recover"), "{all_text}");
    }
}
