use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::{
    event::{self, Event as CEvent, KeyCode},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};

use mpris::{PlayerFinder, PlaybackStatus};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout},
    style::{Modifier, Style},
    widgets::{Block, Borders, Gauge, Paragraph},
    text::{Line, Span},
    Terminal,
};

use reqwest::blocking as reqblocking;

// -------------------------------
// DATA
// -------------------------------

#[derive(Clone, Debug)]
struct TrackInfo {
    title: String,
    artist: String,
    duration: f64, // seconds
    position: f64, // seconds
    is_playing: bool,
}

#[derive(Debug)]
enum Msg {
    Track(TrackInfo),
    LyricsSynced(Vec<(f64, String)>),
    LyricsPlain(Vec<String>),
}

// -------------------------------
// LRC PARSER
// -------------------------------

fn parse_lrc_line(line: &str) -> Option<(f64, String)> {
    // Formato típico: [01:23.45] Texto
    let left = line.find('[')?;
    let right = line.find(']')?;
    let timestamp = &line[left + 1..right];
    let text = line[right + 1..].trim().to_string();

    let mut parts = timestamp.split(':');
    let min: f64 = parts.next()?.parse().ok()?;
    let sec: f64 = parts.next()?.parse().ok()?;
    let total = min * 60.0 + sec;

    Some((total, text))
}

// -------------------------------
// LYRICS FETCH (LRCLIB API)
// -------------------------------

fn fetch_lyrics(artist: &str, title: &str) -> Option<(Vec<(f64, String)>, Vec<String>)> {
    let url = format!(
        "https://lrclib.net/api/get?artist_name={}&track_name={}",
        urlencoding::encode(artist),
        urlencoding::encode(title)
    );

    let resp = reqblocking::get(&url).ok()?;
    if !resp.status().is_success() {
        return None;
    }

    let json: serde_json::Value = resp.json().ok()?;

    let synced = json.get("syncedLyrics").and_then(|v| v.as_str()).unwrap_or("");
    let plain = json.get("plainLyrics").and_then(|v| v.as_str()).unwrap_or("");

    // Parse synced LRC
    let mut parsed_sync: Vec<(f64, String)> = Vec::new();
    for line in synced.lines() {
        if let Some((ts, txt)) = parse_lrc_line(line) {
            parsed_sync.push((ts, txt));
        }
    }

    // Parse plain fallback
    let plain_lines = plain
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();

    Some((parsed_sync, plain_lines))
}

// -------------------------------
// MPRIS POLLER THREAD
// -------------------------------

fn start_mpris_poller(tx: Sender<Msg>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut last_track_key = String::new();

        loop {
            thread::sleep(Duration::from_millis(500));

            let Ok(finder) = PlayerFinder::new() else {
                continue;
            };
            let Ok(player) = finder.find_active() else {
                continue;
            };

            let Ok(metadata) = player.get_metadata() else {
                continue;
            };

            let title = metadata.title().unwrap_or("<unknown>").to_string();
            let artist = metadata
                .artists()
                .and_then(|a| a.get(0).cloned())
                .unwrap_or("<unknown>");

            let duration = metadata.length().map(|l| l.as_secs_f64()).unwrap_or(1.0);
            let position = player.get_position().map(|p| p.as_secs_f64()).unwrap_or(0.0);
            let is_playing = matches!(player.get_playback_status(), Ok(PlaybackStatus::Playing));

            let info = TrackInfo {
                title: title.to_string(),
                artist: artist.to_string(),
                duration,
                position,
                is_playing,
            };

            let _ = tx.send(Msg::Track(info));

            let track_key = format!("{} - {}", title, artist);

            if track_key != last_track_key {
                last_track_key = track_key.clone();

                if let Some((synced, plain)) = fetch_lyrics(&artist, &title) {
                    if !synced.is_empty() {
                        let _ = tx.send(Msg::LyricsSynced(synced));
                    } else {
                        let _ = tx.send(Msg::LyricsPlain(plain));
                    }
                } else {
                    let _ = tx.send(Msg::LyricsPlain(vec![
                        "[No lyrics found]".to_string(),
                    ]));
                }
            }
        }
    })
}

// -------------------------------
// MAIN UI
// -------------------------------

fn main() -> Result<()> {
    // Channels
    let (tx, rx): (Sender<Msg>, Receiver<Msg>) = mpsc::channel();

    // Start MPRIS poller
    let _poller = start_mpris_poller(tx.clone());

    // Setup terminal
    enable_raw_mode()?;
    let mut stdout = std::io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    // UI state
    let mut title = "-".to_string();
    let mut artist = "-".to_string();
    let mut duration = 1.0;
    let mut position = 0.0;
    let mut is_playing = false;

    let mut synced_lyrics: Vec<(f64, String)> = Vec::new();
    let mut plain_lyrics: Vec<String> = vec!["Waiting for song...".to_string()];

    // timebase
    let mut last_tick = Instant::now();

    loop {
        // Messages from poller
        while let Ok(msg) = rx.try_recv() {
            match msg {
                Msg::Track(t) => {
                    title = t.title;
                    artist = t.artist;
                    duration = t.duration.max(1.0);
                    position = t.position;
                    is_playing = t.is_playing;
                    last_tick = Instant::now();
                }
                Msg::LyricsSynced(lines) => {
                    synced_lyrics = lines;
                }
                Msg::LyricsPlain(lines) => {
                    plain_lyrics = lines;
                    synced_lyrics.clear();
                }
            }
        }

        terminal.draw(|f| {
            let area = f.area();

            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(3), // Header (altura válida)
                    Constraint::Length(3), // Progress bar (altura válida)
                    Constraint::Min(3),    // Lyrics
                ])
                .split(area);

            // -------------------------------
            // THEME (moderno)
            // -------------------------------
            use ratatui::style::Color;

            let fg = Color::Gray;          // texto general
            let accent = Color::Cyan;      // resaltados
            let strong = Color::Magenta;   // títulos

            // -------------------------------
            // HEADER (centrado + color)
            // -------------------------------
            let header = Paragraph::new(Line::from(vec![
                Span::styled(&title, Style::default().fg(strong).add_modifier(Modifier::BOLD)),
                Span::raw(" • "),
                Span::styled(&artist, Style::default().fg(accent)),
            ]))
            .alignment(ratatui::layout::Alignment::Center)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(Span::styled("Now Playing", Style::default().fg(accent)))
                    .border_style(Style::default().fg(Color::DarkGray)),
            );
            f.render_widget(header, chunks[0]);

            // -------------------------------
            // PROGRESS BAR MINIMALISTA
            // -------------------------------
            let width = (chunks[1].width - 2) as usize;
            let filled = ((position / duration) * width as f64)
                .clamp(0.0, width as f64) as usize;

            let mut bar = String::new();
            bar.push('[');
            bar.push_str(&"█".repeat(filled));
            bar.push_str(&" ".repeat(width - filled));
            bar.push(']');

            let prog = Paragraph::new(Line::styled(bar, Style::default().fg(accent)))
                .alignment(ratatui::layout::Alignment::Center)
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title(Span::styled("Progress", Style::default().fg(accent)))
                        .border_style(Style::default().fg(Color::DarkGray)),
                );
            f.render_widget(prog, chunks[1]);

            // -------------------------------
            // LYRICS VIEWPORT + COLOR
            // -------------------------------

            let lyrics_lines: Vec<String> = if !synced_lyrics.is_empty() {
                synced_lyrics.iter().map(|(_t, l)| l.clone()).collect()
            } else {
                plain_lyrics.clone()
            };

            let current_idx = if !synced_lyrics.is_empty() {
                let mut idx = 0;
                for i in 0..synced_lyrics.len() {
                    if position >= synced_lyrics[i].0 {
                        idx = i;
                    }
                }
                idx
            } else {
                ((position / duration) * lyrics_lines.len() as f64)
                    .clamp(0.0, (lyrics_lines.len() - 1) as f64) as usize
            };

            let visible_height = (chunks[2].height - 2) as usize;
            let half = visible_height / 2;

            let start = current_idx.saturating_sub(half);
            let end = (start + visible_height).min(lyrics_lines.len());
            let slice = &lyrics_lines[start..end];

            let lines: Vec<Line> = slice
                .iter()
                .enumerate()
                .map(|(i, l)| {
                    let global = start + i;
                    if global == current_idx {
                        Line::from(Span::styled(
                            l.clone(),
                            Style::default()
                                .fg(accent)
                                .add_modifier(Modifier::BOLD),
                        ))
                    } else {
                        Line::from(Span::styled(l.clone(), Style::default().fg(fg)))
                    }
                })
                .collect();

            let lyr = Paragraph::new(lines)
                .alignment(ratatui::layout::Alignment::Center)
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title(Span::styled("Lyrics", Style::default().fg(accent)))
                        .border_style(Style::default().fg(Color::DarkGray)),
                );

            f.render_widget(lyr, chunks[2]);
        })?;

        // Input
        if crossterm::event::poll(Duration::from_millis(150))? {
            if let CEvent::Key(key) = event::read()? {
                match key.code {
                    KeyCode::Char('q') => break,
                    KeyCode::Char(' ') => {
                        if let Ok(finder) = PlayerFinder::new() {
                            if let Ok(player) = finder.find_active() {
                                let _ = player.play_pause();
                            }
                        }
                    }
                    KeyCode::Char('r') => {
                        if let Some((synced, plain)) = fetch_lyrics(&artist, &title) {
                            if !synced.is_empty() {
                                synced_lyrics = synced;
                            } else {
                                plain_lyrics = plain;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        // Update position based on elapsed time
        if is_playing {
            let dt = last_tick.elapsed().as_secs_f64();
            position += dt;
        }
        last_tick = Instant::now();
    }

    // Restore terminal
    disable_raw_mode()?;
    execute!(std::io::stdout(), LeaveAlternateScreen)?;
    Ok(())
}

