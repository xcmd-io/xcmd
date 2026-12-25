use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::{
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{
        Block, Borders, Cell, Clear, List, ListItem, ListState, Paragraph, Row as TableRow, Table,
        TableState, Wrap,
    },
    Frame,
};
use std::ops::Range;
use xcmd_core::listing::LoadState;
use xcmd_core::listing::{split_ext, Columns, Row};
use xcmd_protocol::{ColumnType, Value};

use crate::app::{App, FormRow};

fn clean(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { '�' } else { c })
        .collect()
}

fn column_layout(columns: &Columns, width: u16) -> Vec<(usize, u16)> {
    let mut visible: Vec<_> = columns
        .defs
        .iter()
        .enumerate()
        .filter(|(_, def)| def.visible)
        .map(|(index, _)| (index, 3_u16))
        .collect();
    while visible.len() > 1 && visible.len() * 4 + 8 > usize::from(width) {
        visible.pop();
    }
    let name = visible
        .iter()
        .position(|(index, _)| columns.defs[*index].kind == ColumnType::Name);
    let spacing = visible.len().saturating_sub(1) as u16;
    let mut remaining = width.saturating_sub(spacing);
    if let Some(name) = name {
        visible[name].1 = (width / 3).max(8).min(remaining);
    }
    for (_, cells) in &visible {
        remaining = remaining.saturating_sub(*cells);
    }
    while remaining > 0 {
        let mut expanded = false;
        for (index, cells) in &mut visible {
            let preferred = match columns.defs[*index].kind {
                ColumnType::Name => continue,
                ColumnType::Ext => 5,
                ColumnType::Size | ColumnType::Number => 10,
                ColumnType::DateTime => 16,
                ColumnType::Version => 8,
                ColumnType::Text => 12,
            };
            if *cells < preferred && remaining > 0 {
                *cells += 1;
                remaining -= 1;
                expanded = true;
            }
        }
        if !expanded {
            break;
        }
    }
    if let Some(name) = name {
        visible[name].1 += remaining;
    }
    visible
}

fn column_text(
    columns: &Columns,
    row: &Row,
    index: usize,
    separate_ext: bool,
    marked: bool,
) -> String {
    let kind = columns.defs[index].kind;
    let (stem, ext) = split_ext(&row.entry.name, row.entry.is_dir());
    match kind {
        ColumnType::Name => format!(
            "{}{}",
            if marked {
                "* "
            } else if row.entry.is_dir() {
                "▸ "
            } else {
                "  "
            },
            clean(if separate_ext { stem } else { &row.entry.name }),
        ),
        ColumnType::Ext => clean(ext),
        _ => match columns.value(row, index) {
            None | Some(Value::Null) => String::new(),
            Some(value) => match kind {
                ColumnType::Size => value
                    .as_i64()
                    .map(|bytes| xcmd_core::fmt::size(bytes.max(0) as u64))
                    .unwrap_or_default(),
                ColumnType::DateTime => xcmd_core::fmt::time(value.as_i64()),
                _ => match value {
                    Value::Text(text) => clean(text),
                    Value::Int(value) => value.to_string(),
                    Value::Float(value) => value.to_string(),
                    Value::Null => String::new(),
                },
            },
        },
    }
}

fn areas(area: Rect) -> (Vec<Rect>, Vec<Rect>) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(area);
    let tab_areas = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(rows[0]);
    let panel_areas = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(rows[1]);
    (tab_areas.to_vec(), panel_areas.to_vec())
}

fn tab_label(app: &App, side: usize, index: usize) -> String {
    let panel = &app.panels[side];
    let tab = &panel.tabs[index];
    let host = &app.hosts[tab.plugin];
    if tab.path.is_empty() {
        host.info
            .root_name
            .as_deref()
            .unwrap_or(&host.info.name)
            .to_owned()
    } else {
        xcmd_core::path::file_name(&tab.path, &host.info.sep)
    }
}

fn tab_line(
    app: &App,
    side: usize,
    start_index: usize,
) -> (Line<'static>, Vec<(usize, Range<usize>)>) {
    tab_line_order(app, side, start_index, None)
}

fn tab_line_order(
    app: &App,
    side: usize,
    start_index: usize,
    drop: Option<(usize, usize)>,
) -> (Line<'static>, Vec<(usize, Range<usize>)>) {
    let panel = &app.panels[side];
    let mut order: Vec<_> = (0..panel.tabs.len()).collect();
    if let Some((from, to)) = drop {
        let index = order.remove(from);
        order.insert(to, index);
    }
    let mut spans = Vec::new();
    let mut ranges = Vec::with_capacity(panel.tabs.len().saturating_sub(start_index));
    let mut offset = 0;
    for (position, &index) in order.iter().enumerate().skip(start_index) {
        if position > start_index {
            spans.push(Span::raw("│"));
            offset += Line::raw("│").width();
        }
        let label = format!(" {} ", clean(&tab_label(app, side, index)));
        let style = if index == panel.active_tab {
            Style::default()
                .fg(Color::White)
                .bg(if side == app.active {
                    Color::Blue
                } else {
                    Color::DarkGray
                })
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        let width = Line::raw(label.clone()).width();
        ranges.push((index, offset..offset + width));
        offset += width;
        if drop.is_some_and(|(from, _)| from == index) {
            spans.push(Span::styled(
                " ".repeat(width),
                Style::default().bg(Color::DarkGray),
            ));
        } else {
            spans.push(Span::styled(label, style));
        }
    }
    (Line::from(spans), ranges)
}

fn tab_drop_target(app: &App, side: usize, area: Rect, column: u16) -> usize {
    let bar = tab_bar(app, side, area);
    let x = usize::from(column.saturating_sub(bar.content.x));
    bar.ranges
        .iter()
        .find(|(_, range)| x < range.end)
        .or_else(|| bar.ranges.last())
        .map(|(index, _)| *index)
        .unwrap_or(app.panels[side].active_tab)
}

fn reveal_active_tab(app: &mut App, side: usize, area: Rect) {
    app.panels[side].reveal_tab = false;
    let active = app.panels[side].active_tab;
    if app.panels[side].tab_offset > active {
        app.panels[side].tab_offset = active;
    }
    loop {
        let bar = tab_bar(app, side, area);
        let visible = bar
            .ranges
            .iter()
            .any(|(index, range)| *index == active && range.end <= usize::from(bar.content.width));
        if visible || app.panels[side].tab_offset >= active {
            break;
        }
        app.panels[side].tab_offset += 1;
    }
}

struct TabBar {
    line: Line<'static>,
    ranges: Vec<(usize, Range<usize>)>,
    content: Rect,
    overflowing: bool,
    can_scroll_left: bool,
    can_scroll_right: bool,
}

fn tab_bar(app: &App, side: usize, area: Rect) -> TabBar {
    let panel = &app.panels[side];
    let (all_tabs, _) = tab_line(app, side, 0);
    let overflowing = all_tabs.width() > usize::from(area.width);
    let start = if overflowing {
        panel.tab_offset.min(panel.tabs.len().saturating_sub(1))
    } else {
        0
    };
    let (line, ranges) = tab_line(app, side, start);
    let content = if overflowing {
        Rect::new(
            area.x.saturating_add(1),
            area.y,
            area.width.saturating_sub(2),
            area.height,
        )
    } else {
        area
    };
    let last_tab = panel.tabs.len().saturating_sub(1);
    let can_scroll_right = overflowing
        && ranges
            .iter()
            .find(|(_, range)| range.end > usize::from(content.width))
            .is_some_and(|(index, _)| *index < last_tab);
    TabBar {
        line,
        ranges,
        content,
        overflowing,
        can_scroll_left: overflowing && start > 0,
        can_scroll_right,
    }
}

enum TabHit {
    Tab(usize),
    ScrollLeft,
    ScrollRight,
}

fn tab_hit(app: &App, side: usize, area: Rect, x: u16) -> Option<TabHit> {
    if x < area.x || x >= area.right() {
        return None;
    }
    let bar = tab_bar(app, side, area);
    if bar.overflowing {
        if x == area.x && bar.can_scroll_left {
            return Some(TabHit::ScrollLeft);
        }
        if x == area.right().saturating_sub(1) && bar.can_scroll_right {
            return Some(TabHit::ScrollRight);
        }
    }
    if x < bar.content.x || x >= bar.content.right() {
        return None;
    }
    let local_x = usize::from(x - bar.content.x);
    bar.ranges
        .iter()
        .find_map(|(index, range)| range.contains(&local_x).then_some(TabHit::Tab(*index)))
}

fn drag_scroll_direction(bar: &TabBar, area: Rect, x: u16) -> Option<isize> {
    if !bar.overflowing {
        return None;
    }
    if x <= area.x.saturating_add(1) && bar.can_scroll_left {
        Some(-1)
    } else if x >= area.right().saturating_sub(2) && bar.can_scroll_right {
        Some(1)
    } else {
        None
    }
}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn tab_start(app: &App, side: usize, index: usize, area: Rect) -> Option<u16> {
    let (_, ranges) = tab_line(app, side, 0);
    let offset = u16::try_from(ranges.iter().find(|(i, _)| *i == index)?.1.start).ok()?;
    Some(area.x.saturating_add(offset))
}

pub fn handle_mouse(app: &mut App, event: MouseEvent, area: Rect) {
    if app.palette.is_some() || app.places.is_some() || !app.forms.is_empty() {
        return;
    }
    let (tab_areas, panel_areas) = areas(area);
    let x = event.column;
    let y = event.row;
    let tab_at = tab_areas.iter().enumerate().find_map(|(side, rect)| {
        if y != rect.y || x < rect.x || x >= rect.right() {
            return None;
        }
        tab_hit(app, side, *rect, x).map(|hit| (side, hit))
    });
    match event.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            if let Some((side, hit)) = tab_at {
                match hit {
                    TabHit::Tab(index) => app.begin_tab_drag(side, index, x, y),
                    TabHit::ScrollLeft => app.mouse_tabs_scroll(side, -1),
                    TabHit::ScrollRight => app.mouse_tabs_scroll(side, 1),
                }
                return;
            }
            if let Some((side, rect)) = panel_areas.iter().enumerate().find(|(_, rect)| {
                x >= rect.x && x < rect.right() && y >= rect.y && y < rect.bottom()
            }) {
                let inner_top = rect.y.saturating_add(2);
                let inner_bottom = rect.bottom().saturating_sub(1);
                if y >= inner_top
                    && y < inner_bottom
                    && x > rect.x
                    && x < rect.right().saturating_sub(1)
                {
                    let row = usize::from(y - inner_top);
                    let cursor = app.panels[side].offset + row;
                    if cursor < app.panels[side].len() {
                        app.mouse_panel_click(side, cursor, MouseButton::Left);
                    }
                }
            }
        }
        MouseEventKind::Down(button @ (MouseButton::Middle | MouseButton::Right)) => {
            if let (MouseButton::Middle, Some((side, TabHit::Tab(index)))) = (button, tab_at) {
                app.close_tab_at(side, index);
                return;
            }
            if let Some((side, rect)) = panel_areas.iter().enumerate().find(|(_, rect)| {
                x >= rect.x && x < rect.right() && y >= rect.y && y < rect.bottom()
            }) {
                let inner_top = rect.y.saturating_add(2);
                let inner_bottom = rect.bottom().saturating_sub(1);
                if y >= inner_top && y < inner_bottom {
                    let cursor = app.panels[side].offset + usize::from(y - inner_top);
                    if cursor < app.panels[side].len() {
                        app.mouse_panel_click(side, cursor, button);
                        if button == MouseButton::Right {
                            app.toggle_mark(false);
                        }
                    }
                }
            }
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            app.update_tab_drag_position(x, y);
            if let Some((drag_side, _, _, _)) = app.tab_drag_preview() {
                if y == tab_areas[drag_side].y {
                    let bar = tab_bar(app, drag_side, tab_areas[drag_side]);
                    if let Some(delta) = drag_scroll_direction(&bar, tab_areas[drag_side], x) {
                        app.auto_scroll_dragged_tab(drag_side, delta);
                    }
                }
            }
        }
        MouseEventKind::Up(MouseButton::Left) => {
            if let Some((side, _, _, _)) = app.tab_drag_preview() {
                let rect = tab_areas[side];
                if y == rect.y && x >= rect.x && x < rect.right() {
                    let target = tab_drop_target(app, side, rect, x);
                    app.finish_tab_drag(side, target);
                    reveal_active_tab(app, side, rect);
                } else {
                    app.cancel_tab_drag();
                }
            }
        }
        MouseEventKind::ScrollUp
        | MouseEventKind::ScrollDown
        | MouseEventKind::ScrollLeft
        | MouseEventKind::ScrollRight => {
            if let Some((side, _)) = tab_areas
                .iter()
                .enumerate()
                .find(|(_, rect)| y == rect.y && x >= rect.x && x < rect.right())
            {
                let bar = tab_bar(app, side, tab_areas[side]);
                if bar.overflowing {
                    let delta = match event.kind {
                        MouseEventKind::ScrollUp | MouseEventKind::ScrollLeft => -1,
                        _ => 1,
                    };
                    app.mouse_tabs_scroll(side, delta);
                    return;
                }
            }
            if matches!(
                event.kind,
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
            ) {
                if let Some((side, _rect)) = panel_areas.iter().enumerate().find(|(_, rect)| {
                    x >= rect.x && x < rect.right() && y >= rect.y && y < rect.bottom()
                }) {
                    app.mouse_panel_scroll(
                        side,
                        if matches!(event.kind, MouseEventKind::ScrollUp) {
                            -3
                        } else {
                            3
                        },
                    );
                }
            }
        }
        _ => {}
    }
}

pub fn draw(frame: &mut Frame<'_>, app: &mut App) {
    let (tab_areas, panel_areas) = areas(frame.area());
    if let Some((side, _, column, row)) = app.tab_drag_preview() {
        if row == tab_areas[side].y {
            let bar = tab_bar(app, side, tab_areas[side]);
            if let Some(delta) = drag_scroll_direction(&bar, tab_areas[side], column) {
                app.auto_scroll_dragged_tab(side, delta);
            }
        }
    }
    for (side, area) in tab_areas.iter().enumerate() {
        if app.panels[side].reveal_tab {
            reveal_active_tab(app, side, *area);
        }
        let bar = tab_bar(app, side, *area);
        if bar.overflowing {
            let left = Rect::new(area.x, area.y, 1, area.height);
            let right = Rect::new(area.right().saturating_sub(1), area.y, 1, area.height);
            let arrow_style = |enabled| {
                Style::default()
                    .fg(if enabled {
                        Color::LightBlue
                    } else {
                        Color::DarkGray
                    })
                    .add_modifier(Modifier::BOLD)
            };
            frame.render_widget(
                Paragraph::new("<").style(arrow_style(bar.can_scroll_left)),
                left,
            );
            frame.render_widget(
                Paragraph::new(">").style(arrow_style(bar.can_scroll_right)),
                right,
            );
        } else {
            app.panels[side].tab_offset = 0;
        }
        let line = if let Some((drag_side, from, column, _)) = app.tab_drag_preview() {
            if side == drag_side {
                let target = tab_drop_target(app, side, *area, column);
                let start = if bar.overflowing {
                    app.panels[side].tab_offset
                } else {
                    0
                };
                tab_line_order(app, side, start, Some((from, target))).0
            } else {
                bar.line
            }
        } else {
            bar.line
        };
        frame.render_widget(Paragraph::new(line), bar.content);
    }
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(frame.area());
    for (side, area) in panel_areas.iter().enumerate() {
        let panel = &mut app.panels[side];
        panel.page = usize::from(area.height.saturating_sub(2).saturating_sub(1)).max(1);
        let host = &app.hosts[panel.plugin];
        let title = if panel.listing.path.is_empty() {
            host.info.root_name.as_deref().unwrap_or(&host.info.name)
        } else {
            &panel.listing.path
        };
        let block = Block::default()
            .title(format!(" {} ", clean(title)))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(if side == app.active {
                Color::LightBlue
            } else {
                Color::DarkGray
            }));
        let columns = panel.listing.columns();
        let layout = column_layout(columns, area.width.saturating_sub(2));
        let separate_ext = layout
            .iter()
            .any(|(index, _)| columns.defs[*index].kind == ColumnType::Ext);
        let header = TableRow::new(
            layout
                .iter()
                .map(|(index, _)| Cell::from(clean(&columns.defs[*index].label))),
        )
        .style(
            Style::default()
                .fg(Color::Gray)
                .add_modifier(Modifier::BOLD),
        );
        let mut items = Vec::new();
        if panel.listing.parent.is_some() {
            items.push(
                TableRow::new(layout.iter().map(|(index, _)| {
                    Cell::from(if columns.defs[*index].kind == ColumnType::Name {
                        "▸ .."
                    } else {
                        ""
                    })
                }))
                .style(Style::default().fg(Color::Yellow)),
            );
        }
        items.extend(
            (0..panel.listing.len())
                .filter_map(|index| panel.listing.get(index))
                .map(|row| {
                    let directory = row.entry.is_dir();
                    let marked = panel.marked.contains(&row.entry.name);
                    TableRow::new(layout.iter().map(|(index, _)| {
                        let text = column_text(columns, row, *index, separate_ext, marked);
                        let alignment = if columns.defs[*index].kind.right_aligned() {
                            Alignment::Right
                        } else {
                            Alignment::Left
                        };
                        Cell::from(Line::raw(text).alignment(alignment))
                    }))
                    .style(Style::default().fg(if marked {
                        Color::LightYellow
                    } else if directory {
                        Color::Yellow
                    } else {
                        Color::White
                    }))
                }),
        );
        let selected = (!panel.manual_scroll
            || (panel.cursor >= panel.offset
                && panel.cursor < panel.offset.saturating_add(panel.page)))
        .then_some(panel.cursor);
        let mut state = TableState::default()
            .with_offset(panel.offset)
            .with_selected(selected);
        frame.render_stateful_widget(
            Table::new(
                items,
                layout.iter().map(|(_, width)| Constraint::Length(*width)),
            )
            .column_spacing(1)
            .header(header)
            .block(block)
            .row_highlight_style(
                Style::default()
                    .bg(if side == app.active {
                        Color::Blue
                    } else {
                        Color::DarkGray
                    })
                    .add_modifier(Modifier::BOLD),
            ),
            *area,
            &mut state,
        );
        panel.offset = state.offset();
    }
    let panel = &app.panels[app.active];
    let status = match &panel.listing.state {
        LoadState::Loading => "Loading...".to_owned(),
        LoadState::Cancelled => format!("Cancelled ({} items)", panel.listing.len()),
        LoadState::Failed(error) => format!("Error: {error}"),
        _ => format!(
            "{} items, {} selected",
            panel.listing.len(),
            panel.marked.len()
        ),
    };
    let message = if let Some(operation) = app.operation_status() {
        format!("{operation} {}", app.message)
    } else if app.message.is_empty() {
        status
    } else {
        format!("{} | {status}", app.message)
    };
    frame.render_widget(
        Paragraph::new(clean(&message)).style(Style::default().fg(Color::Yellow)),
        rows[2],
    );
    frame.render_widget(
        Paragraph::new(
            "F1 palette  F2 rename  F5 copy  F6 move  F7 mkdir  F8 delete  F9 places  F10 quit",
        )
        .style(Style::default().fg(Color::Black).bg(Color::Gray)),
        rows[3],
    );
    if let Some((side, index, column, _)) = app.tab_drag_preview() {
        let content = tab_bar(app, side, tab_areas[side]).content;
        let label = format!("[ {} ]", clean(&tab_label(app, side, index)));
        let width = Line::raw(label.clone())
            .width()
            .min(usize::from(content.width)) as u16;
        if width > 0 && content.height > 0 {
            let left = column
                .saturating_sub(width / 2)
                .max(content.x)
                .min(content.right().saturating_sub(width));
            frame.render_widget(
                Paragraph::new(label).style(
                    Style::default()
                        .fg(Color::White)
                        .bg(Color::LightBlue)
                        .add_modifier(Modifier::BOLD),
                ),
                Rect::new(left, content.y, width, 1),
            );
        }
    }
    if let Some(palette) = &app.palette {
        let matches = palette.matches();
        let height = matches.len().min(12) as u16 + 4;
        let area = centered(frame.area(), 60, height.max(5));
        frame.render_widget(Clear, area);
        let block = Block::default()
            .title(" Command palette — type to search, Enter to run, Esc to close ")
            .borders(Borders::ALL);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let parts = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(1), Constraint::Min(1)])
            .split(inner);
        frame.render_widget(
            Paragraph::new(format!("> {}", clean(&palette.query)))
                .style(Style::default().fg(Color::Yellow)),
            parts[0],
        );
        let items: Vec<_> = matches
            .iter()
            .map(|&index| ListItem::new(crate::app::PALETTE_COMMANDS[index].title))
            .collect();
        let mut state = ListState::default().with_selected(
            (!items.is_empty()).then_some(palette.cursor.min(items.len().saturating_sub(1))),
        );
        frame.render_stateful_widget(
            List::new(items).highlight_style(Style::default().bg(Color::Blue).fg(Color::White)),
            parts[1],
            &mut state,
        );
    }
    if let Some(places) = &app.places {
        let area = centered(frame.area(), 60, 16);
        frame.render_widget(Clear, area);
        let entries = places.entries();
        let list = List::new(
            entries
                .iter()
                .map(|place| ListItem::new(clean(&place.name)))
                .collect::<Vec<_>>(),
        )
        .block(
            Block::default()
                .title(" Places — Enter to open, Esc to cancel ")
                .borders(Borders::ALL),
        )
        .highlight_style(Style::default().bg(Color::Blue).fg(Color::White));
        let mut state =
            ListState::default().with_selected((!entries.is_empty()).then_some(places.cursor));
        frame.render_stateful_widget(list, area, &mut state);
    }
    if let Some(form) = app.forms.front_mut() {
        let width = (frame.area().width.saturating_mul(70) / 100)
            .max(20)
            .min(frame.area().width)
            .saturating_sub(2)
            .max(1);
        let message_lines: usize = form
            .message
            .split('\n')
            .map(|line| line.chars().count().max(1).div_ceil(width as usize))
            .sum::<usize>()
            .max(1);
        let rows = form.rows();
        let focused = rows.get(form.focus).copied();
        // A field is its label and its value; the choices share a line.
        let lines_of = |row: &FormRow| match row {
            FormRow::Field(_) => 2,
            FormRow::Section(_) => 1,
            FormRow::Choice(_) => 0,
        };
        let height = (rows.iter().map(lines_of).sum::<usize>() as u16)
            .saturating_add(message_lines as u16)
            .saturating_add(7);
        let area = centered(frame.area(), 70, height);
        frame.render_widget(Clear, area);
        let block = Block::default()
            .title(format!(" {} ", clean(&form.title)))
            .borders(Borders::ALL);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let mut lines: Vec<_> = form
            .message
            .split('\n')
            .map(|line| Line::raw(clean(line)))
            .collect();
        lines.push(Line::default());
        for row in &rows {
            let lit = Some(*row) == focused;
            let field = match *row {
                FormRow::Field(i) => &form.fields[i],
                FormRow::Section(i) => {
                    let section = &form.sections[i];
                    let text = format!(
                        "{} {}  {}",
                        if section.open { "▾" } else { "▸" },
                        clean(&section.label),
                        clean(&section.summary_of(&form.fields))
                    );
                    let style = Style::default().fg(Color::White);
                    lines.push(Line::styled(text, if lit { style.bg(Color::Blue) } else { style }));
                    continue;
                }
                FormRow::Choice(_) => break,
            };
            let label = format!(
                "{}{}{}",
                clean(&field.label),
                if field.required { " *" } else { "" },
                if field.suggestions.is_empty() { "" } else { "  (Ctrl+↓ ↑: suggestions)" }
            );
            lines.push(Line::styled(label, Style::default().fg(Color::Gray)));
            let value = if field.secret {
                "•".repeat(field.value.chars().count())
            } else {
                clean(&field.value)
            };
            lines.push(Line::styled(
                format!(" {value} "),
                Style::default()
                    .bg(if lit {
                        Color::Blue
                    } else {
                        Color::DarkGray
                    })
                    .fg(Color::White),
            ));
        }
        lines.push(Line::default());
        let choices = form
            .choices
            .iter()
            .enumerate()
            .map(|(index, choice)| {
                Span::styled(
                    format!(" {} ", clean(&choice.label)),
                    Style::default().fg(Color::White).bg(
                        if focused == Some(FormRow::Choice(index)) {
                            Color::Blue
                        } else {
                            Color::DarkGray
                        },
                    ),
                )
            })
            .collect::<Vec<_>>();
        lines.push(Line::from(choices));
        if let Some(error) = &form.error {
            lines.push(Line::styled(clean(error), Style::default().fg(Color::Red)));
        }
        lines.push(Line::styled(
            "Tab: next  Ctrl+A: clear field  PgUp/PgDn: scroll  Enter: submit  Esc: cancel",
            Style::default().fg(Color::Gray),
        ));
        let focus_line =
            message_lines
                .saturating_add(2)
                .saturating_add(rows[..form.focus.min(rows.len())].iter().map(lines_of).sum::<usize>() + 1);
        let automatic = focus_line.saturating_sub(inner.height.saturating_sub(1) as usize) as u16;
        let total_width: usize = lines.iter().map(|line| line.width().max(1)).sum();
        let max_scroll = total_width.min(u16::MAX as usize) as u16;
        let scroll = form.scroll.unwrap_or(automatic).min(max_scroll);
        form.scroll = Some(scroll);
        frame.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .scroll((scroll, 0)),
            inner,
        );
    }
}

fn centered(area: Rect, percent: u16, height: u16) -> Rect {
    let width = area.width.saturating_mul(percent) / 100;
    let width = width.max(20).min(area.width);
    let height = height.min(area.height);
    let horizontal = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Length((area.width - width) / 2),
            Constraint::Length(width),
            Constraint::Min(0),
        ])
        .split(area);
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length((area.height - height) / 2),
            Constraint::Length(height),
            Constraint::Min(0),
        ])
        .split(horizontal[1]);
    vertical[1]
}

#[cfg(test)]
mod tests {
    #[test]
    fn terminal_control_characters_are_not_rendered() {
        assert_eq!(super::clean("name\u{1b}[2J\n"), "name�[2J�");
    }
}
