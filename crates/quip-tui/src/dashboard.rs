//! Live, read-only overview for `quip status`.

/// One card sampled on the same host as the monitored daemon.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Card {
    /// UUID digest from the same driver sample as the index.
    pub device_id: String,
    pub index: Option<u32>,
    pub name: String,
    pub total_mib: Option<u64>,
    pub free_mib: Option<u64>,
    pub utilization: Option<u8>,
    /// Memory charged to the daemon's own worker. Shared by every
    /// request in the model, including the model's resident weights.
    pub worker_mib: Option<u64>,
    /// The worker is on this device even when its memory is unknown.
    pub worker: bool,
}

use crate::terminal::events::Events;
use crate::{TerminalMode, TuiError, app::render::truncate, terminal::TerminalGuard};
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind};
use quip_types::{
    ChatActivity, EngineBackend, EnginePool, EngineStatus, EventSequence, GpuBudget,
    MAX_ACTIVITY_ROWS,
};
use ratatui::{
    style::{Color, Stylize},
    text::{Line, Span},
    widgets::Paragraph,
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::{
    signal::unix::{SignalKind, signal},
    time::{Instant, MissedTickBehavior, interval},
};
use unicode_width::UnicodeWidthStr;

/// Job progress arrives independently of the rest of the dashboard.
#[derive(Clone, Default)]
pub enum ModelJobs {
    #[default]
    Loading,
    Unavailable,
    Ready {
        daemon_pid: u32,
        lines: Vec<String>,
    },
}

#[derive(Default)]
pub struct Snapshot {
    pub daemon_pid: u32,
    pub cursor: EventSequence,
    /// None if the daemon predates the activity query.
    pub chats: Option<Vec<ChatActivity>>,
    pub models: ModelJobs,
    pub engine: Option<EngineStatus>,
    pub cards: Vec<Card>,
    pub unified: Option<String>,
}

#[derive(Default)]
struct View {
    sample: Option<Snapshot>,
    received: Option<Instant>,
    disconnected: bool,
    offset: usize,
}

fn clean(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() && !matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
        .collect()
}

fn column(value: &str, width: usize) -> String {
    let clipped = truncate(&clean(value), width, "…");
    let padding = width.saturating_sub(clipped.width());
    clipped + &" ".repeat(padding)
}

fn gib(n: u64) -> String {
    format!("{:.1}", n as f64 / 1024.0)
}

// A reservation is an exact count. Only 131072 tokens should read as 128K.
fn reservation(tokens: u64) -> String {
    if tokens > 0 && tokens.is_multiple_of(1024) {
        format!("{}K", tokens / 1024)
    } else {
        tokens.to_string()
    }
}

fn gauge(width: usize, value: u64, total: u64, worker: Option<u64>) -> Vec<Span<'static>> {
    let cells = |n: u64| {
        ((n.min(total) as u128 * width as u128 + u128::from(total / 2)) / u128::from(total.max(1)))
            as usize
    };
    let used = cells(value);
    let own = cells(worker.unwrap_or_default()).min(used);
    vec![
        "█".repeat(own).cyan(),
        "█".repeat(used - own).fg(if worker.is_some() {
            Color::Yellow
        } else {
            Color::Green
        }),
        "░".repeat(width - used).dark_gray(),
    ]
}

/// The pool counts reservations across the worker, including slots that
/// are draining or storing. Its queue covers only requests waiting for slots.
fn pool_lines(pool: &EnginePool, width: usize) -> Vec<Line<'static>> {
    // Keep a count with its label when the whole field fits on a fresh row.
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut field = |span: Span<'static>| {
        if let Some(line) = lines.last_mut()
            && line.width() + 2 + span.width() <= width
        {
            line.spans.extend(["  ".into(), span]);
        } else if span.width() < width {
            lines.push(Line::from(vec![" ".into(), span]));
        } else {
            lines.extend(crate::transcript::text_lines(&[span], width as u16));
        }
    };

    let phases = match (pool.draining, pool.storing) {
        (0, 0) => String::new(),
        (d, 0) => format!(" ({d} draining)"),
        (0, s) => format!(" ({s} storing)"),
        (d, s) => format!(" ({d} draining, {s} storing)"),
    };
    field(format!("Slots {}/{}{phases}", pool.occupied, pool.slots).cyan());
    if pool.limit < pool.slots {
        field(format!("limit {}", pool.limit).yellow());
    }
    if pool.queued > 0 {
        field(format!("slot queue {}", pool.queued).yellow());
        if let Some(wait) = pool.waiting_for {
            field(format!("first waits for {}", wait.description()).yellow());
        }
    }
    if let (Some(reserved), Some(shared)) = (pool.reserved_tokens, pool.shared_tokens) {
        field(format!("{reserved}/{shared} tokens reserved").cyan());
        // A pool can have spare slots but little unreserved context.
        // Show the difference only when it costs no chat rows.
        if let Some(left) = shared.checked_sub(reserved)
            && let Some(line) = lines.last_mut()
        {
            let extra = format!("  {left} unreserved").cyan();
            if line.width() + extra.width() <= width {
                line.spans.push(extra);
            }
        }
    }
    lines
}

fn budget_lines(
    budget: &GpuBudget,
    sampled_total: Option<u64>,
    width: usize,
) -> Vec<Line<'static>> {
    let percent = budget.percent;
    // The cached card size can lag the driver. Keep the configured share
    // visible without displaying a contradictory amount.
    let mib = budget
        .budget_mib
        .filter(|_| sampled_total.is_none() || sampled_total == budget.cached_total_mib);
    let amount = match (percent, mib) {
        (0, _) => "off (0%)".into(),
        (_, Some(mib)) => format!("{} GiB ({percent}%)", gib(mib)),
        (_, None) => format!("{percent}%"),
    };
    let mut line = Line::from(format!("   Quip budget {amount}").cyan());
    if let Some(current) = budget.launched_percent.filter(|&p| p != percent) {
        let previous = format!("   running {current}%");
        if line.width() + previous.width() > width {
            return vec![line, Line::from(previous.yellow())];
        }
        line.spans.push(previous.yellow());
    }
    vec![line]
}

impl Card {
    fn label(&self) -> String {
        self.index.map_or_else(|| "?".into(), |i| i.to_string())
    }

    fn lines(&self, width: usize) -> Vec<Line<'static>> {
        let mut title = vec![
            format!(" GPU {}  ", self.label()).cyan().bold(),
            column(&self.name, width.saturating_sub(44).clamp(10, 32)).bold(),
        ];
        if let Some(p) = self.utilization {
            title.push(format!("   load {p:3}% ").into());
            title.extend(gauge(
                width.saturating_sub(44).clamp(6, 20),
                p.into(),
                100,
                None,
            ));
        } else {
            title.push("   load unavailable".dark_gray());
        }
        let mut memory = vec!["   VRAM  ".into()];
        let mut split = Vec::new();
        if let Some((total, free)) = self
            .total_mib
            .zip(self.free_mib)
            .filter(|(t, f)| *t > 0 && f <= t)
        {
            let used = total - free;
            let worker = self.worker_mib.filter(|&n| n <= used);
            memory.extend(gauge(
                width.saturating_sub(58).clamp(6, 30),
                used,
                total,
                worker,
            ));
            memory.push(format!("  {}/{} GiB", gib(used), gib(total)).into());
            if let Some(mib) = worker {
                let line = if width < 60 { &mut split } else { &mut memory };
                line.push(format!("  Quip {}", gib(mib)).cyan());
                line.push(format!("  other {}", gib(used - mib)).yellow());
            }
        } else {
            memory.push("unavailable".dark_gray());
        }
        if self.worker && self.worker_mib.is_none() {
            memory.push("  Quip shared".cyan());
        }
        let mut lines = vec![Line::from(title), Line::from(memory)];
        if !split.is_empty() {
            lines.push(Line::from(split));
        }
        lines
    }
}

fn elapsed(now: u64, start: Option<u64>) -> String {
    let Some(start) = start else {
        return "—".into();
    };
    let seconds = now.saturating_sub(start) / 1000;
    if seconds >= 3600 {
        format!("{}h {:02}m", seconds / 3600, seconds / 60 % 60)
    } else {
        format!("{}m {:02}s", seconds / 60, seconds % 60)
    }
}

impl Snapshot {
    fn backend(&self) -> &'static str {
        match self.engine.as_ref().map(|e| e.backend) {
            Some(EngineBackend::LlamaCpp) => "llama.cpp",
            Some(EngineBackend::Omlx) => "oMLX",
            Some(EngineBackend::External) => "External",
            Some(EngineBackend::None) => "No model engine",
            None => "Engine unavailable",
        }
    }

    fn placement(&self, chat: &ChatActivity) -> (String, Option<String>) {
        let Some(engine) = &self.engine else {
            return ("—".into(), None);
        };
        let Some(row) = engine
            .assignments
            .iter()
            .find(|r| Some(r.run) == chat.run_id)
        else {
            let place = if chat.state == "Queued" {
                "Queued"
            } else {
                "—"
            };
            return (place.into(), None);
        };
        if !row.admitted {
            return ("Queued".into(), None);
        }
        let cards = self
            .cards
            .iter()
            .filter(|c| c.worker)
            .map(Card::label)
            .collect::<Vec<_>>();
        let mut place = match engine.backend {
            EngineBackend::LlamaCpp if !cards.is_empty() => format!("GPU {}", cards.join("+")),
            EngineBackend::Omlx => "Unified".into(),
            _ => "Managed".into(),
        };
        if let Some(slot) = row.slot {
            place.push_str(&format!(" · S{}", slot + 1));
            return (place, row.reserved_tokens.map(reservation));
        }
        (place, None)
    }

    fn lines(&self, width: usize, now: u64) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        let mut info = vec![format!(" {}", self.backend()).bold()];
        if let Some(engine) = &self.engine {
            if engine.inhibited {
                info.push("  Stopped".yellow());
            }
            if let Some(load) = engine.activity {
                info.push(
                    format!(
                        "  {} loaded  {} loading  ",
                        load.loaded_models, load.loading_models
                    )
                    .into(),
                );
                info.push(format!("{} active", load.active_requests).green());
                info.push(format!("  {} queued", load.queued_requests).yellow());
            }
            if engine.activity.is_none() && !engine.assignments.is_empty() {
                let serving = engine.assignments.iter().filter(|r| r.admitted).count();
                let waiting = engine.assignments.len() - serving;
                info.push(format!("  {serving} active").green());
                info.push(format!("  {waiting} queued").yellow());
            }
            if engine.probe.is_some() {
                info.push("  Probing".cyan());
            }
        }
        lines.push(Line::from(info));
        if let Some(reason) = self.engine.as_ref().and_then(|e| e.gpu_wait.as_deref()) {
            lines.push(Line::from(format!(" {}", clean(reason)).yellow()));
        }
        // Reuse the spacer so the pool normally costs no chat rows.
        if let Some(pool) = self.engine.as_ref().and_then(|e| e.pool.as_deref()) {
            lines.extend(pool_lines(pool, width));
        } else {
            lines.push(Line::default());
        }
        if let Some(text) = &self.unified {
            lines.push(Line::from(format!(" {}", clean(text)).cyan()));
        } else if self.cards.is_empty() {
            lines.push(Line::from(" GPU readings unavailable".dark_gray()));
        }
        let budgets = self
            .engine
            .as_ref()
            .map_or(&[][..], |e| e.gpu_budgets.as_slice());
        for card in &self.cards {
            lines.extend(card.lines(width));
            if let Some(budget) = budgets.iter().find(|b| b.device_id == card.device_id) {
                lines.extend(budget_lines(budget, card.total_mib, width));
            } else if !budgets.is_empty() {
                lines.push(Line::from("   Quip budget unavailable".dark_gray()));
            }
        }
        let mut missing = budgets
            .iter()
            .filter(|budget| {
                !self
                    .cards
                    .iter()
                    .any(|card| card.device_id == budget.device_id)
            })
            .peekable();
        if missing.peek().is_some() {
            lines.push(Line::from(" Cached GPU budgets".dark_gray()));
            for budget in missing {
                lines.push(Line::from(format!(" {}", clean(&budget.label))));
                lines.extend(budget_lines(budget, None, width));
            }
        }
        if self.cards.iter().any(|c| c.worker) {
            lines.push(Line::from(
                " VRAM is shared across the worker’s slots.".dark_gray(),
            ));
        }
        lines.push(Line::default());
        self.chat_lines(&mut lines, width, now);
        match &self.models {
            ModelJobs::Unavailable => lines.push(Line::from(" Model jobs unavailable".dark_gray())),
            // The two samples may straddle a daemon restart.
            ModelJobs::Ready {
                daemon_pid,
                lines: jobs,
            } if *daemon_pid == self.daemon_pid => {
                if jobs.is_empty() {
                    return lines;
                }
                lines.push(Line::default());
                lines.push(Line::from(" MODELS".bold().cyan()));
                for job in jobs {
                    // Keep continuations indented and include wrapped lines in
                    // the scroll range so the whole resume command is visible.
                    let detail = job.starts_with("    ");
                    let indent = if detail { "    " } else { "  " };
                    let indent = &indent[..indent.len().min(width.saturating_sub(1))];
                    let content = Span::raw(clean(job.trim_start()));
                    let content = if detail { content } else { content.bold() };
                    let available = (width - indent.len()) as u16;
                    for mut line in crate::transcript::text_lines(&[content], available) {
                        line.spans.insert(0, Span::raw(indent));
                        lines.push(line);
                    }
                }
            }
            ModelJobs::Loading | ModelJobs::Ready { .. } => {
                lines.push(Line::from(" Reading model jobs…".dark_gray()))
            }
        }
        lines
    }

    fn chat_lines(&self, lines: &mut Vec<Line<'static>>, width: usize, now: u64) {
        let Some(rows) = &self.chats else {
            lines.push(Line::from(" Update the daemon to see live chats.".yellow()));
            return;
        };
        let agents = rows.iter().filter(|r| r.id != r.root_id).count();
        let roots = rows.len() - agents;
        let mut heading = vec![
            " ACTIVE CHATS  ".bold().cyan(),
            format!(
                "{roots} {}  ·  {agents} {}",
                if roots == 1 { "chat" } else { "chats" },
                if agents == 1 { "agent" } else { "agents" }
            )
            .into(),
        ];
        if rows.len() >= MAX_ACTIVITY_ROWS {
            heading.push(format!("  first {MAX_ACTIVITY_ROWS} rows").yellow());
        }
        lines.push(Line::from(heading));
        if rows.is_empty() {
            lines.push(Line::from(" No chats running".dark_gray()));
            return;
        }
        // Only make room for reservations reported for visible chats.
        // Keep exact token counts whole, even at irregular window sizes.
        let placements: Vec<_> = rows.iter().map(|chat| self.placement(chat)).collect();
        let reserved = placements
            .iter()
            .filter_map(|(_, tokens)| tokens.as_ref())
            .map(|tokens| tokens.len().max("RESERVED".len()))
            .max()
            .filter(|size| width >= size + 24);
        let available = width - reserved.map_or(0, |size| size + 1);
        let compact = available < 52;
        let wide = width >= 74 && available >= 65;
        let large = available >= 96;
        let (placement, task_width) = if large {
            (20, 23)
        } else if reserved.is_some() && (available < 36 || (wide && available < 74)) {
            (13, 14)
        } else {
            (15, 17)
        };
        let name_width = if compact {
            available.saturating_sub(task_width + 2)
        } else if wide {
            (available / 4).clamp(17, 36)
        } else {
            available.saturating_sub(placement + task_width + 4).max(8)
        };
        let model_width = available.saturating_sub(name_width + task_width + placement + 14);
        let head = |s: &str, n: usize| column(s, n).dark_gray();
        let mut columns = vec![
            " ".into(),
            head("CHAT / AGENT", name_width),
            " ".into(),
            head("ACTIVITY", task_width),
            " ".into(),
            head("PLACEMENT", placement),
        ];
        if compact {
            columns.truncate(4);
        }
        if let Some(size) = reserved {
            columns.extend([" ".into(), head("RESERVED", size)]);
        }
        if wide {
            columns.extend([
                " ".into(),
                head("ELAPSED", 9),
                " ".into(),
                head("MODEL", model_width),
            ]);
        }
        lines.push(Line::from(columns));
        for (chat, (place, tokens)) in rows.iter().zip(placements) {
            let child = chat.id != chat.root_id;
            let name = if chat.name.is_empty() {
                // Sessions created together share the leading timestamp.
                let id = chat.id.to_string();
                let room = name_width.saturating_sub(if child { 4 } else { 0 });
                if room >= 18 {
                    id.chars().take(room).collect()
                } else {
                    format!("…{}", &id[id.len() - 8..])
                }
            } else {
                chat.name.clone()
            };
            let title = if child { format!("  ↳ {name}") } else { name };
            let state = column(&chat.state, task_width);
            let state = if chat.state == "Idle" {
                state.dark_gray()
            } else if chat.state.starts_with("Wait")
                || matches!(
                    chat.state.as_str(),
                    "Queued" | "Wake scheduled" | "Wake due"
                )
            {
                state.yellow()
            } else {
                state.green()
            };
            let mut line = vec![
                " ".into(),
                column(&title, name_width).bold(),
                " ".into(),
                state,
                " ".into(),
                column(&place, placement).cyan(),
            ];
            let model = match chat.effort.as_deref() {
                Some(effort) => format!("{} {effort}", chat.model),
                None => chat.model.clone(),
            };
            let age = elapsed(now, chat.started_at);
            if compact {
                line.truncate(4);
            }
            if let Some(size) = reserved {
                line.extend([
                    " ".into(),
                    column(tokens.as_deref().unwrap_or("—"), size).cyan(),
                ]);
            }
            if wide {
                line.extend([
                    " ".into(),
                    column(&age, 9).into(),
                    " ".into(),
                    column(&model, model_width).into(),
                ]);
            }
            lines.push(Line::from(line));
            if compact {
                lines.push(Line::from(vec![
                    "   ".into(),
                    column(&place, placement).cyan(),
                    format!(" {age}  {}", clean(&model)).dark_gray(),
                ]));
            } else if !wide {
                lines.push(Line::from(
                    format!("    {age}  {}", clean(&model)).dark_gray(),
                ));
            }
        }
    }
}

impl View {
    fn draw(&mut self, term: &mut TerminalGuard) -> Result<usize, TuiError> {
        let size = term.terminal.size()?;
        let height = usize::from(size.height).saturating_sub(2);
        let width = usize::from(size.width);
        let frame = self.frame(width, height);
        term.draw_synchronized(|t| {
            t.draw(|f| f.render_widget(Paragraph::new(frame), f.area()))
                .map(|_| ())
        })?;
        Ok(height)
    }

    fn frame(&mut self, width: usize, height: usize) -> Vec<Line<'static>> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let mut lines = self
            .sample
            .as_ref()
            .map_or_else(Vec::new, |s| s.lines(width, now.as_millis() as u64));
        let total = lines.len();
        self.offset = self.offset.min(total.saturating_sub(height));
        let age = self.received.map_or(0, |t| t.elapsed().as_secs());
        let status = if self.disconnected {
            format!("● Reconnecting  ·  sample age {age}s").yellow()
        } else if self.sample.is_none() {
            "Connecting…".to_string().yellow()
        } else if age >= 3 {
            format!("● Refreshing  ·  sample age {age}s").yellow()
        } else {
            "● Live".to_string().green()
        };
        let mut title = vec![" QUIP STATUS  ".cyan().bold(), status];
        if let Some(sample) = &self.sample {
            title.push(
                format!(
                    "   daemon {}  ·  event {}",
                    sample.daemon_pid, sample.cursor
                )
                .dark_gray(),
            );
        }
        let mut frame = vec![Line::from(title)];
        frame.extend(lines.drain(..).skip(self.offset).take(height));
        frame.resize(1 + height, Line::default());
        let scroll = if total > height {
            format!(
                "   ↑↓ scroll  {}–{} of {}",
                self.offset + 1,
                self.offset + height,
                total
            )
        } else {
            String::new()
        };
        frame.push(Line::from(
            format!(" q quit   r refresh{scroll}").dark_gray(),
        ));
        frame
    }
}

/// Run at most one read at a time. Input and resize remain live during
/// a slow driver read, and dropping the view cancels the outstanding read.
pub async fn watch(mut sample: impl AsyncFnMut() -> Option<Snapshot>) -> Result<(), TuiError> {
    let mut terminal = TerminalGuard::enter(TerminalMode::Fullscreen)?;
    let mut events = Events::new()?;
    let mut interrupts = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    let mut clock = interval(Duration::from_secs(1));
    clock.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut view = View::default();
    let mut next = Instant::now();
    'refresh: loop {
        let deadline = next;
        let read = async {
            tokio::time::sleep_until(deadline).await;
            sample().await
        };
        tokio::pin!(read);
        loop {
            let page = view.draw(&mut terminal)?.max(1);

            tokio::select! {
                _=interrupts.recv()=>break 'refresh,
                _=terminate.recv()=>break 'refresh,
                _=hangup.recv()=>break 'refresh,
                _=clock.tick()=>{},
                data=&mut read=>{
                    view.disconnected=data.is_none();
                    if let Some(data)=data {view.sample=Some(data);view.received=Some(Instant::now());}
                    next=Instant::now()+Duration::from_secs(1);
                    continue 'refresh;
                }
                event=events.next()=>match event.transpose()?{
                    None=>break 'refresh,
                    Some(Event::Key(key)) if key.kind!=KeyEventKind::Release=>{
                        match key.code {
                            KeyCode::Char('q' | 'Q')|KeyCode::Esc=>break 'refresh,
                            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL)=>break 'refresh,
                            KeyCode::Char('r' | 'R')=>{next=Instant::now(); continue 'refresh;},
                            KeyCode::Up=>view.offset=view.offset.saturating_sub(1),
                            KeyCode::Down=>view.offset=view.offset.saturating_add(1),
                            KeyCode::PageUp=>view.offset=view.offset.saturating_sub(page),
                            KeyCode::PageDown=>view.offset=view.offset.saturating_add(page),
                            KeyCode::Home=>view.offset=0,
                            KeyCode::End=>view.offset=usize::MAX,
                            _=>continue,
                        }
                    }
                    Some(Event::Mouse(mouse))=>match mouse.kind{
                        MouseEventKind::ScrollUp=>view.offset=view.offset.saturating_sub(3),
                        MouseEventKind::ScrollDown=>view.offset=view.offset.saturating_add(3),
                        _=>continue,
                    },
                    _=>{}
                },
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::{EngineAssignment, RunId, SessionId};

    fn activity(name: &str) -> ChatActivity {
        let id = SessionId::new();
        ChatActivity {
            id,
            root_id: id,
            parent_id: None,
            name: name.into(),
            model: "Qwen".into(),
            effort: Some("High".into()),
            state: "Thinking".into(),
            started_at: Some(1_000),
            run_id: Some(RunId::new()),
        }
    }

    fn screen(view: &mut View, width: u16, height: u16) -> String {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        let frame = view.frame(usize::from(width), usize::from(height) - 2);
        terminal
            .draw(|f| f.render_widget(Paragraph::new(frame), f.area()))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .chunks(usize::from(width))
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn model_jobs_wrap_and_scroll_below_gpu_and_chat_activity() {
        let mut view = View {
            sample: Some(Snapshot {
                cards: vec![Card {
                    index: Some(0),
                    name: "RTX".into(),
                    ..Default::default()
                }],
                chats: Some(vec![activity("Build")]),
                models: ModelJobs::Ready {
                    daemon_pid: 0,
                    lines: vec![
                        "  qwen4  Downloading  23%".into(),
                        "  other  Paused  57%".into(),
                        "    Keeps the partial download.".into(),
                        "    Next: quip model resume other to finish downloading.".into(),
                    ],
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        let top = screen(&mut view, 40, 13);
        assert!(
            top.contains("GPU 0") && top.contains("Build") && top.contains("↑↓ scroll"),
            "{top}"
        );
        assert!(!top.contains("finish downloading."));
        view.offset = usize::MAX;
        let end = screen(&mut view, 40, 13);
        assert!(
            end.contains("MODELS") && end.contains("qwen4  Downloading  23%"),
            "{end}"
        );
        assert!(
            end.contains("other  Paused  57%") && end.contains("    Next: quip model resume other"),
            "{end}"
        );
        assert!(end.contains("    finish downloading."), "{end}");
        let wide = screen(&mut view, 120, 24);
        assert_eq!(view.offset, 0);
        assert!(
            wide.contains("Build") && wide.contains("finish downloading."),
            "{wide}"
        );
    }

    #[test]
    fn wake_and_monitor_states_fit_compact_and_wide_screens() {
        let states = ["Wake scheduled", "Wake due", "Monitoring", "Monitor + bash"];
        let chats = states
            .map(|state| ChatActivity {
                state: state.into(),
                started_at: None,
                run_id: None,
                ..activity("Watch")
            })
            .to_vec();
        let mut view = View {
            sample: Some(Snapshot {
                chats: Some(chats),
                ..Snapshot::default()
            }),
            ..Default::default()
        };
        for width in [44, 118] {
            let text = screen(&mut view, width, 32);
            for state in states {
                assert!(text.contains(state), "{text}");
            }
        }
    }

    #[test]
    fn model_jobs_are_independent_of_the_chat_list() {
        let mut view = View {
            sample: Some(Snapshot::default()),
            ..Default::default()
        };
        assert!(screen(&mut view, 80, 24).contains("Reading model jobs"));
        view.sample.as_mut().unwrap().models = ModelJobs::Ready {
            daemon_pid: 123,
            lines: vec!["old sample".into()],
        };
        let reconnecting = screen(&mut view, 80, 24);
        assert!(
            reconnecting.contains("Reading model jobs") && !reconnecting.contains("old sample")
        );
        view.sample.as_mut().unwrap().models = ModelJobs::Unavailable;
        assert!(screen(&mut view, 80, 24).contains("Model jobs unavailable"));
        view.sample.as_mut().unwrap().models = ModelJobs::Ready {
            daemon_pid: 0,
            lines: Vec::new(),
        };
        let empty = screen(&mut view, 80, 24);
        assert!(!empty.contains("Model jobs unavailable") && !empty.contains("MODELS"));
        view.sample.as_mut().unwrap().models = ModelJobs::Ready {
            daemon_pid: 0,
            lines: vec!["  qwen4  Failed\n\x1b\u{202e}".into()],
        };
        let text = screen(&mut view, 80, 24);
        assert!(
            text.contains("Update the daemon") && text.contains("qwen4  Failed"),
            "{text}"
        );
        assert!(!text.contains(['\x1b', '\u{202e}']));
        view.sample.as_mut().unwrap().chats = Some(Vec::new());
        let text = screen(&mut view, 80, 24);
        assert!(
            text.contains("No chats running") && text.contains("qwen4  Failed"),
            "{text}"
        );
    }

    fn split_worker() -> Snapshot {
        let chat = activity("Build");
        let mut child = activity("Hinton");
        child.parent_id = Some(chat.id);
        child.root_id = chat.id;
        child.state = "Queued".into();
        let engine = EngineStatus {
            backend: EngineBackend::LlamaCpp,
            process_id: Some(1),
            activity: None,
            pool: None,
            affected_runs: vec![],
            gpu_wait: None,
            probe: None,
            gpus: vec![],
            next_gpus: None,
            gpu_switch_error: None,
            gpu_budgets: vec![
                GpuBudget {
                    device_id: "card-1".into(),
                    label: "GPU 0".into(),
                    cached_total_mib: Some(24_576),
                    percent: 75,
                    budget_mib: Some(18_432),
                    launched_percent: Some(100),
                },
                GpuBudget {
                    device_id: "card-0".into(),
                    label: "GPU 1".into(),
                    cached_total_mib: Some(24_576),
                    percent: 0,
                    budget_mib: Some(0),
                    launched_percent: Some(100),
                },
            ],
            inhibited: false,
            assignments: vec![
                EngineAssignment {
                    run: chat.run_id.unwrap(),
                    admitted: true,
                    slot: Some(1),
                    reserved_tokens: None,
                },
                EngineAssignment {
                    run: child.run_id.unwrap(),
                    admitted: false,
                    slot: None,
                    reserved_tokens: None,
                },
            ],
        };
        Snapshot {
            engine: Some(engine),
            cards: (0..2)
                .map(|index| Card {
                    device_id: format!("card-{index}"),
                    index: Some(index),
                    name: "RTX".into(),
                    total_mib: Some(24576),
                    free_mib: Some(2048),
                    worker_mib: Some(20480),
                    utilization: Some(73),
                    worker: true,
                })
                .collect(),
            chats: Some(vec![chat, child]),
            ..Default::default()
        }
    }

    #[test]
    fn live_chat_reservations_stay_with_their_slots_across_resize() {
        let mut sample = split_worker();
        let second = activity("Review");
        let engine = sample.engine.as_mut().unwrap();
        engine.assignments[0].reserved_tokens = Some(131_072);
        engine.assignments.push(EngineAssignment {
            run: second.run_id.unwrap(),
            admitted: true,
            slot: Some(0),
            reserved_tokens: Some(262_144),
        });
        sample.chats.as_mut().unwrap().push(second);
        let mut view = View {
            sample: Some(sample),
            ..Default::default()
        };
        for width in [40, 52, 64, 74, 80, 96, 120] {
            let text = screen(&mut view, width, 32);
            let row = |name: &str| text.lines().find(|line| line.contains(name)).unwrap();
            assert!(row("CHAT / AGENT").contains("RESERVED"), "{text}");
            assert!(row("Build").contains("128K"), "{text}");
            assert!(row("Review").contains("256K"), "{text}");
            assert!(row("↳ Hinton").contains('—'), "{text}");
            assert_eq!(text.matches("128K").count(), 1, "{text}");
            assert_eq!(text.matches("256K").count(), 1, "{text}");
            assert!(
                text.contains("GPU 0+1 · S2") && text.contains("GPU 0+1 · S1"),
                "{text}"
            );
            if width >= 74 {
                assert!(
                    row("Build").contains("S2") && row("Review").contains("S1"),
                    "{text}"
                );
                assert!(row("Review").contains("Qwen"), "{text}");
            }
        }
    }

    #[test]
    fn reservations_require_a_matching_admitted_slot_and_keep_an_exact_size() {
        let mut view = View {
            sample: Some(split_worker()),
            ..Default::default()
        };
        let old = screen(&mut view, 80, 24);
        assert!(!old.contains("RESERVED"), "{old}");
        let engine = view.sample.as_mut().unwrap().engine.as_mut().unwrap();
        // A queued row or a stale run from a different sample must never
        // give the visible child a reservation.
        engine.assignments[1].reserved_tokens = Some(524_288);
        engine.assignments[1].slot = Some(0);
        engine.assignments.push(EngineAssignment {
            run: RunId::new(),
            admitted: true,
            slot: Some(2),
            reserved_tokens: Some(262_144),
        });
        for (tokens, label) in [(128_000, "125K"), (131_073, "131073")] {
            let engine = view.sample.as_mut().unwrap().engine.as_mut().unwrap();
            engine.assignments[0].reserved_tokens = Some(tokens);
            for width in [40, 80] {
                let text = screen(&mut view, width, 24);
                assert!(text.contains(label) && !text.contains("128K"), "{text}");
                assert!(!text.contains("512K") && !text.contains("256K"), "{text}");
            }
        }
        let engine = view.sample.as_mut().unwrap().engine.as_mut().unwrap();
        engine.assignments[0].slot = None;
        let unpooled = screen(&mut view, 80, 24);
        assert!(
            !unpooled.contains("RESERVED") && !unpooled.contains("131073"),
            "{unpooled}"
        );
    }

    #[test]
    fn slot_pressure_and_shared_reservations_are_shown_once_above_both_cards() {
        let mut view = View {
            sample: Some(split_worker()),
            ..Default::default()
        };
        let before = screen(&mut view, 80, 24);
        assert!(!before.contains("Slots") && !before.contains("tokens reserved"));
        let engine = view.sample.as_mut().unwrap().engine.as_mut().unwrap();
        // An engine waiter can still be outside the reservation queue.
        engine.assignments.push(EngineAssignment {
            run: RunId::new(),
            admitted: false,
            slot: None,
            reserved_tokens: None,
        });
        engine.pool = Some(Box::new(EnginePool {
            slots: 4,
            limit: 1,
            occupied: 2,
            draining: 1,
            storing: 0,
            queued: 1,
            waiting_for: None,
            reserved_tokens: Some(393_216),
            shared_tokens: Some(523_776),
        }));

        let slots = "Slots 2/4 (1 draining)  limit 1";
        let tokens = "393216/523776 tokens reserved";
        for width in [40, 80, 120] {
            let text = screen(&mut view, width, 24);
            assert!(text.contains("1 active  2 queued"), "{text}");
            assert!(
                text.contains(slots) && text.contains("slot queue 1"),
                "{text}"
            );
            assert_eq!(text.matches(tokens).count(), 1, "{text}");
            if width >= 80 {
                assert!(text.contains(&format!("{slots}  slot queue 1  {tokens}")));
                assert!(text.contains("↳ Hinton") && text.contains("GPU 0+1 · S2"));
            }
            if width == 80 {
                let chats = |s: &str| s.lines().position(|row| row.contains("ACTIVE CHATS"));
                assert_eq!(chats(&text), chats(&before));
            }
        }
    }

    #[test]
    fn unreserved_tokens_fit_beside_the_shared_budget_or_stay_hidden() {
        let mut pool = EnginePool {
            slots: 5,
            limit: 5,
            occupied: 3,
            draining: 0,
            storing: 0,
            queued: 1,
            waiting_for: None,
            reserved_tokens: Some(2 * 262_144 + 131_072),
            shared_tokens: Some(657_152),
        };
        let summary = |pool: &EnginePool, width| {
            let rows = pool_lines(pool, width);
            assert_eq!(rows.len(), 1);
            rows[0].to_string()
        };
        let base = " Slots 3/5  slot queue 1  655360/657152 tokens reserved";
        let detail = format!("{base}  1792 unreserved");
        assert_eq!(summary(&pool, 80), detail);
        assert_eq!(summary(&pool, detail.len()), detail);
        assert_eq!(summary(&pool, detail.len() - 1), base);

        pool.waiting_for = Some(quip_types::PoolWait::SharedContext);
        for width in [24, 41, 80, 160] {
            let lines = pool_lines(&pool, width);
            assert!(lines.iter().all(|line| line.width() <= width));
            let text = lines
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" ");
            let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(text.contains("first waits for shared context"), "{text}");
        }
        pool.queued = 0;
        assert!(!summary(&pool, 80).contains("first waits for"));
        pool.queued = 1;
        pool.waiting_for = None;
        pool.reserved_tokens = pool.shared_tokens;
        assert!(summary(&pool, 80).ends_with("  0 unreserved"));
        pool.reserved_tokens = Some(657_153);
        assert!(!summary(&pool, 80).contains("unreserved"));
        pool.shared_tokens = None;
        assert_eq!(summary(&pool, 80), " Slots 3/5  slot queue 1");
    }

    #[test]
    fn fixed_slots_include_drains_and_stores_without_a_shared_token_count() {
        let pool = EnginePool {
            slots: 4,
            limit: 4,
            occupied: 3,
            draining: 1,
            storing: 1,
            queued: 0,
            waiting_for: None,
            reserved_tokens: None,
            shared_tokens: None,
        };
        let rows = pool_lines(&pool, 80);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].to_string(), " Slots 3/4 (1 draining, 1 storing)");
        assert!(pool_lines(&pool, 16).iter().all(|row| row.width() <= 16));
    }

    #[test]
    fn a_split_worker_and_queued_child_share_no_fictitious_memory_totals() {
        let mut snapshot = split_worker();
        let chats = snapshot.chats.as_ref().unwrap();
        assert_eq!(snapshot.placement(&chats[0]), ("GPU 0+1 · S2".into(), None));
        assert_eq!(snapshot.placement(&chats[1]), ("Queued".into(), None));
        for width in [40, 80, 120] {
            let lines = snapshot.lines(width, 153_000);
            let text = lines
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                text.contains("73%") && text.contains("Quip 20.0") && text.contains("other 2.0"),
                "{text}"
            );
            assert!(
                text.contains("↳ Hinton")
                    && text.contains("2m 32s")
                    && text.contains("GPU 0+1 · S2"),
                "{text}"
            );
            assert!(!text.contains("10.0 GiB"));
            let (first, second) = text.split_once(" GPU 1  ").unwrap();
            assert!(first.contains("Quip budget off (0%)"));
            assert!(second.contains("Quip budget 18.0 GiB (75%)"));
            assert_eq!(text.matches("running 100%").count(), 2);
        }
        snapshot.cards[1].total_mib = Some(32768);
        assert!(
            !snapshot
                .lines(80, 0)
                .iter()
                .any(|line| line.to_string().contains("18.0 GiB"))
        );
        snapshot.cards.pop();
        let partial = snapshot
            .lines(80, 0)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let (live, cached) = partial.split_once(" Cached GPU budgets").unwrap();
        assert!(live.contains("Quip budget off (0%)"));
        assert!(!live.contains("18.0 GiB"));
        assert!(cached.contains("18.0 GiB (75%)"));
        assert!(!cached.contains("Quip budget off"));
        assert_eq!(partial.matches("Quip budget ").count(), 2);
        snapshot.cards.clear();
        let text = snapshot
            .lines(80, 0)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Cached GPU budgets") && text.contains("18.0 GiB (75%)"));
        assert!(!text.contains("Quip 20.0"));
    }

    #[test]
    fn unavailable_data_and_empty_activity_are_distinct_and_names_cannot_control_the_terminal() {
        let mut sample = Snapshot::default();
        let text = |sample: &Snapshot| {
            sample
                .lines(118, 0)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(text(&sample).contains("Update the daemon"));
        sample.chats = Some(vec![]);
        assert!(text(&sample).contains("No chats running"));
        sample.chats = Some(vec![activity("build\x1b]2;evil\x07\nnext\u{202e}")]);
        assert!(!text(&sample).contains(['\x1b', '\x07', '\u{202e}']));
        assert_eq!(column("abc界", 4).width(), 4);
        assert_eq!(elapsed(9_000, Some(10_000)), "0m 00s");
    }
}
