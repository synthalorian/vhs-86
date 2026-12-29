mod config;
mod files;

use config::{Config, KeyCodeChar, parse_color};
use crossterm::{
    ExecutableCommand,
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use fuzzy_matcher::FuzzyMatcher;
use fuzzy_matcher::skim::SkimMatcherV2;
use notify::{
    Config as NotifyConfig, Event as NotifyEvent, RecommendedWatcher, RecursiveMode, Watcher,
};
use ratatui::{
    Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap},
};
use ratatui_image::{StatefulImage, picker::Picker, protocol::StatefulProtocol};
use std::collections::{HashSet, VecDeque};
use std::io::{self, stdout};
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};
use syntect::easy::HighlightLines;
use syntect::highlighting::ThemeSet;
use syntect::parsing::SyntaxSet;
use syntect::util::LinesWithEndings;
use walkdir::WalkDir;

/// Pending file operation stored in the clipboard.
#[derive(Debug, Clone)]
enum Operation {
    Copy,
    Move,
}

/// UI mode driving input handling and rendering.
#[derive(Debug, Clone)]
enum Mode {
    Normal,
    Search,
    Rename(String), // old name
    BatchRename,    // batch rename pattern input
    Confirm(ConfirmAction),
    Command(String),     // command input
    ShellInput(String),  // shell command input
    ShellOutput(String), // display shell output
    FileViewer,          // view file content with syntax highlighting or hex
    FuzzyFinder(String), // recursive fuzzy finder
    Bookmarks,           // bookmark list and jump
}

/// Actions that require a y/n confirmation.
#[derive(Debug, Clone)]
enum ConfirmAction {
    Delete(PathBuf),
    DeleteBatch(Vec<PathBuf>),
    Overwrite(PathBuf, PathBuf, Operation),
}

/// File sorting mode.
#[derive(Debug, Clone, Copy, PartialEq)]
enum SortBy {
    Name,
    Size,
    Modified,
}

/// Main application state.
struct App {
    current_dir: PathBuf,
    files: Vec<(String, bool)>,
    selected: usize,
    show_hidden: bool,
    config: Config,
    mode: Mode,
    clipboard: Vec<(PathBuf, Operation)>,
    status_message: Option<(String, Instant)>,
    search_query: String,
    search_matches: Vec<usize>,
    search_selected: usize,
    rename_input: String,
    selected_indices: HashSet<usize>, // batch selection
    themes: Vec<(String, Config)>,    // available themes
    sort_by: SortBy,
    filter_ext: Option<String>,
    list_height: u16,
    g_pending: bool,
    picker: Picker,
    image_state: Option<StatefulProtocol>,
    last_image_path: Option<PathBuf>,
    batch_rename_input: String,
    file_viewer_content: Vec<(String, Style)>,
    file_viewer_scroll: usize,
    file_viewer_title: String,
    fuzzy_finder_paths: Vec<PathBuf>,
    fuzzy_finder_matches: Vec<usize>,
    fuzzy_finder_selected: usize,
    shell_input: String,
    shell_scroll: usize,
    bookmark_selected: usize,
    syntax_set: SyntaxSet,
    theme_set: ThemeSet,
    config_rx: Option<mpsc::Receiver<()>>,
    _config_watcher: Option<RecommendedWatcher>,
    config_last_modified: Option<SystemTime>,
    should_quit: bool,
    pending_overwrites: VecDeque<(PathBuf, PathBuf, Operation)>,
    file_viewer_height: usize,
}

impl App {
    fn new(initial_dir: PathBuf, config: Config) -> Self {
        let themes = config::load_themes();
        let picker = Picker::from_query_stdio().unwrap_or_else(|_| Picker::halfblocks());
        let syntax_set = SyntaxSet::load_defaults_newlines();
        let theme_set = ThemeSet::load_defaults();
        let (config_watcher, config_rx) = setup_config_watcher();
        let mut app = Self {
            current_dir: initial_dir.clone(),
            files: Self::list_files(&initial_dir, true, SortBy::Name, None),
            selected: 0,
            show_hidden: true,
            config,
            mode: Mode::Normal,
            clipboard: Vec::new(),
            status_message: None,
            search_query: String::new(),
            search_matches: Vec::new(),
            search_selected: 0,
            rename_input: String::new(),
            selected_indices: HashSet::new(),
            themes,
            sort_by: SortBy::Name,
            filter_ext: None,
            list_height: 10,
            g_pending: false,
            picker,
            image_state: None,
            last_image_path: None,
            batch_rename_input: String::new(),
            file_viewer_content: Vec::new(),
            file_viewer_scroll: 0,
            file_viewer_title: String::new(),
            fuzzy_finder_paths: Vec::new(),
            fuzzy_finder_matches: Vec::new(),
            fuzzy_finder_selected: 0,
            shell_input: String::new(),
            shell_scroll: 0,
            bookmark_selected: 0,
            syntax_set,
            theme_set,
            config_rx,
            _config_watcher: config_watcher,
            config_last_modified: None,
            should_quit: false,
            pending_overwrites: VecDeque::new(),
            file_viewer_height: 20,
        };
        app.clamp_selection();
        app
    }

    fn list_files(
        dir: &Path,
        show_hidden: bool,
        sort_by: SortBy,
        filter_ext: Option<&str>,
    ) -> Vec<(String, bool)> {
        let mut files = vec![];
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if !show_hidden && name.starts_with('.') && name != "." {
                    continue;
                }
                let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);

                // Apply extension filter (only to files, not directories)
                if !is_dir && let Some(ext_filter) = filter_ext {
                    let file_ext = Path::new(&name)
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.to_ascii_lowercase());
                    if file_ext != Some(ext_filter.to_ascii_lowercase()) {
                        continue;
                    }
                }

                files.push((name, is_dir));
            }
        }
        files.sort_by(|a, b| {
            // Directories first
            match (a.1, b.1) {
                (true, false) => return std::cmp::Ordering::Less,
                (false, true) => return std::cmp::Ordering::Greater,
                _ => {}
            }
            // Then by selected sort mode
            match sort_by {
                SortBy::Name => a.0.cmp(&b.0),
                SortBy::Size => {
                    let size_a = std::fs::metadata(dir.join(&a.0))
                        .map(|m| m.len())
                        .unwrap_or(0);
                    let size_b = std::fs::metadata(dir.join(&b.0))
                        .map(|m| m.len())
                        .unwrap_or(0);
                    size_a.cmp(&size_b)
                }
                SortBy::Modified => {
                    let time_a = std::fs::metadata(dir.join(&a.0))
                        .and_then(|m| m.modified())
                        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                    let time_b = std::fs::metadata(dir.join(&b.0))
                        .and_then(|m| m.modified())
                        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                    time_a.cmp(&time_b)
                }
            }
        });
        files
    }

    fn refresh(&mut self) {
        self.files = Self::list_files(
            &self.current_dir,
            self.show_hidden,
            self.sort_by,
            self.filter_ext.as_deref(),
        );
        self.clamp_selection();
        self.selected_indices.clear();
    }

    fn clamp_selection(&mut self) {
        if self.files.is_empty() {
            self.selected = 0;
        } else if self.selected >= self.files.len() {
            self.selected = self.files.len() - 1;
        }
    }

    fn selected_path(&self) -> Option<PathBuf> {
        self.files
            .get(self.selected)
            .map(|(name, _)| self.current_dir.join(name))
    }

    fn selected_name(&self) -> Option<&String> {
        self.files.get(self.selected).map(|(name, _)| name)
    }

    fn set_status(&mut self, msg: String) {
        self.status_message = Some((msg, Instant::now() + Duration::from_secs(4)));
    }

    fn clear_status_if_expired(&mut self) {
        if let Some((_, until)) = &self.status_message
            && Instant::now() > *until
        {
            self.status_message = None;
        }
    }

    fn update_image_preview(&mut self) {
        let current = self.selected_path();
        if current == self.last_image_path {
            return;
        }
        self.last_image_path = current.clone();
        self.image_state = None;

        if let Some(ref path) = current
            && path.is_file()
            && files::is_image_file(path)
            && let Ok(reader) = image::ImageReader::open(path)
            && let Ok(dyn_img) = reader.decode()
        {
            self.image_state = Some(self.picker.new_resize_protocol(dyn_img));
        }
    }

    fn check_config_reload(&mut self) {
        let has_event = match &self.config_rx {
            Some(rx) => {
                let mut any = false;
                while rx.try_recv().is_ok() {
                    any = true;
                }
                any
            }
            None => false,
        };
        if !has_event {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
        // Debounce duplicate watcher events: only reload when the
        // config file's mtime actually changed since the last reload.
        let mtime = config::config_path()
            .and_then(|p| std::fs::metadata(p).ok())
            .and_then(|m| m.modified().ok());
        if mtime.is_some() && mtime == self.config_last_modified {
            return;
        }
        self.config_last_modified = mtime;
        let new_config = config::load_config();
        self.config.colors = new_config.colors.clone();
        self.config.keys = new_config.keys.clone();
        self.config.active_theme = new_config.active_theme.clone();
        self.config.bookmarks = new_config.bookmarks.clone();
        if self.bookmark_selected >= self.config.bookmarks.len() {
            self.bookmark_selected = self.config.bookmarks.len().saturating_sub(1);
        }
        self.set_status("Config reloaded".to_string());
    }

    fn open_file_viewer(&mut self) {
        if let Some(path) = self.selected_path() {
            if !path.is_file() {
                self.set_status("Not a file".to_string());
                return;
            }
            self.file_viewer_title = path.display().to_string();
            self.file_viewer_scroll = 0;
            self.file_viewer_content.clear();

            if files::is_text_file(&path) {
                use std::io::Read;
                let mut buf = Vec::new();
                let read_result = std::fs::File::open(&path).and_then(|file| {
                    file.take(MAX_VIEWER_BYTES).read_to_end(&mut buf)?;
                    Ok(())
                });
                match read_result {
                    Ok(()) => {
                        let truncated = std::fs::metadata(&path)
                            .map(|m| m.len() > MAX_VIEWER_BYTES)
                            .unwrap_or(false);
                        let content = String::from_utf8_lossy(&buf);
                        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
                        let syntax = self
                            .syntax_set
                            .find_syntax_by_extension(ext)
                            .or_else(|| self.syntax_set.find_syntax_by_first_line(&content))
                            .unwrap_or_else(|| self.syntax_set.find_syntax_plain_text());
                        let theme = &self.theme_set.themes["base16-ocean.dark"];
                        let mut highlighter = HighlightLines::new(syntax, theme);
                        for line in LinesWithEndings::from(content.as_ref()) {
                            let highlighted = highlighter
                                .highlight_line(line, &self.syntax_set)
                                .unwrap_or_default();
                            let mut line_text = String::new();
                            let mut line_style = Style::default();
                            if highlighted.is_empty() {
                                line_text = line.trim_end_matches(['\r', '\n']).to_string();
                            } else {
                                for (style, text) in highlighted {
                                    line_text.push_str(text);
                                    line_style = Style::default().fg(Color::Rgb(
                                        style.foreground.r,
                                        style.foreground.g,
                                        style.foreground.b,
                                    ));
                                }
                            }
                            self.file_viewer_content.push((
                                line_text.trim_end_matches(['\r', '\n']).to_string(),
                                line_style,
                            ));
                        }
                        self.mode = Mode::FileViewer;
                        if truncated {
                            self.set_status("Showing first 1 MiB of file".to_string());
                        }
                    }
                    Err(e) => self.set_status(files::format_err(e)),
                }
            } else {
                match files::hex_dump(&path, 2048) {
                    Ok(hex) => {
                        for line in hex.lines() {
                            self.file_viewer_content
                                .push((line.to_string(), Style::default().fg(Color::Yellow)));
                        }
                        self.mode = Mode::FileViewer;
                    }
                    Err(e) => self.set_status(files::format_err(e)),
                }
            }
        }
    }

    fn open_fuzzy_finder(&mut self) {
        self.fuzzy_finder_paths.clear();
        self.fuzzy_finder_matches.clear();
        self.fuzzy_finder_selected = 0;
        for entry in WalkDir::new(&self.current_dir).into_iter().flatten() {
            let path = entry.path().to_path_buf();
            if path != self.current_dir {
                self.fuzzy_finder_paths.push(path);
            }
        }
        self.mode = Mode::FuzzyFinder(String::new());
        self.update_fuzzy_finder();
    }

    fn update_fuzzy_finder(&mut self) {
        let matcher = SkimMatcherV2::default();
        let query = match &self.mode {
            Mode::FuzzyFinder(q) => q.to_lowercase(),
            _ => return,
        };
        self.fuzzy_finder_matches = self
            .fuzzy_finder_paths
            .iter()
            .enumerate()
            .filter_map(|(i, path)| {
                let name = path
                    .strip_prefix(&self.current_dir)
                    .unwrap_or(path)
                    .to_string_lossy()
                    .to_string();
                matcher.fuzzy_match(&name.to_lowercase(), &query).map(|_| i)
            })
            .collect();
        self.fuzzy_finder_selected = 0;
    }

    fn run_shell_command(&mut self, cmd: &str) {
        if cmd.trim().is_empty() {
            return;
        }
        let output = StdCommand::new("sh")
            .arg("-c")
            .arg(cmd)
            .current_dir(&self.current_dir)
            .output();
        match output {
            Ok(result) => {
                let stdout = String::from_utf8_lossy(&result.stdout);
                let stderr = String::from_utf8_lossy(&result.stderr);
                let mut combined = format!("$ {}\n", cmd);
                if !stdout.is_empty() {
                    combined.push_str(&stdout);
                }
                if !stderr.is_empty() {
                    combined.push_str("\n[stderr]\n");
                    combined.push_str(&stderr);
                }
                if stdout.is_empty() && stderr.is_empty() {
                    combined.push_str("(no output)");
                }
                self.shell_scroll = 0;
                self.mode = Mode::ShellOutput(combined);
                self.refresh();
            }
            Err(e) => self.set_status(format!("Shell error: {}", e)),
        }
    }

    fn jump_to_bookmark(&mut self, index: usize) {
        if let Some(path_str) = self.config.bookmarks.get(index) {
            let path = PathBuf::from(path_str);
            if path.is_dir() {
                self.current_dir = path;
                self.refresh();
                self.selected = 0;
                self.mode = Mode::Normal;
            } else {
                self.set_status(format!("Bookmark not found: {}", path_str));
            }
        }
    }

    fn add_bookmark(&mut self) {
        let path_str = self.current_dir.to_string_lossy().to_string();
        if self.config.bookmarks.contains(&path_str) {
            self.set_status("Directory already bookmarked".to_string());
            return;
        }
        self.config.bookmarks.push(path_str.clone());
        config::save_config(&self.config);
        self.set_status(format!("Bookmarked: {}", path_str));
    }

    fn remove_bookmark(&mut self, index: usize) {
        if index < self.config.bookmarks.len() {
            let removed = self.config.bookmarks.remove(index);
            config::save_config(&self.config);
            self.set_status(format!("Removed bookmark: {}", removed));
            if self.bookmark_selected >= self.config.bookmarks.len() && self.bookmark_selected > 0 {
                self.bookmark_selected -= 1;
            }
        }
    }

    fn handle_key(&mut self, code: KeyCode, modifiers: KeyModifiers) {
        let key = KeyCodeChar::from(code);
        let plain_text_key =
            !modifiers.contains(KeyModifiers::CONTROL) && !modifiers.contains(KeyModifiers::ALT);

        match &mut self.mode {
            Mode::Confirm(action) => {
                let plain = !modifiers.contains(KeyModifiers::CONTROL)
                    && !modifiers.contains(KeyModifiers::ALT);
                let is_confirm = plain
                    && (matches!(code, KeyCode::Char('y' | 'Y'))
                        || config::key_matches(&self.config.keys.confirm, &key));
                let is_cancel = code == KeyCode::Esc
                    || (plain
                        && (matches!(code, KeyCode::Char('n' | 'N'))
                            || key == KeyCodeChar::Enter
                            || config::key_matches(&self.config.keys.cancel, &key)));
                if is_confirm {
                    let is_overwrite = matches!(action, ConfirmAction::Overwrite(..));
                    let action = action.clone();
                    self.execute_confirm(action);
                    if is_overwrite
                        && let Some((src, dst, op)) = self.pending_overwrites.pop_front()
                    {
                        self.mode = Mode::Confirm(ConfirmAction::Overwrite(src, dst, op));
                    } else {
                        if is_overwrite {
                            self.clipboard.clear();
                        }
                        self.mode = Mode::Normal;
                    }
                } else if is_cancel {
                    self.pending_overwrites.clear();
                    self.mode = Mode::Normal;
                }
            }
            Mode::Rename(old) => match code {
                KeyCode::Esc => self.mode = Mode::Normal,
                KeyCode::Enter => {
                    let old_name = old.clone();
                    let new_name = self.rename_input.clone();
                    self.rename_input.clear();
                    self.perform_rename(&old_name, &new_name);
                    self.mode = Mode::Normal;
                }
                KeyCode::Backspace => {
                    self.rename_input.pop();
                }
                KeyCode::Char(c) if plain_text_key => self.rename_input.push(c),
                _ => {}
            },
            Mode::BatchRename => match code {
                KeyCode::Esc => {
                    self.batch_rename_input.clear();
                    self.mode = Mode::Normal;
                }
                KeyCode::Enter => {
                    let pattern = self.batch_rename_input.clone();
                    self.batch_rename_input.clear();
                    self.perform_batch_rename(&pattern);
                    self.mode = Mode::Normal;
                }
                KeyCode::Backspace => {
                    self.batch_rename_input.pop();
                }
                KeyCode::Char(c) if plain_text_key => self.batch_rename_input.push(c),
                _ => {}
            },
            Mode::Search => match code {
                KeyCode::Esc => {
                    self.search_query.clear();
                    self.search_matches.clear();
                    self.mode = Mode::Normal;
                }
                KeyCode::Enter => {
                    if let Some(&idx) = self.search_matches.get(self.search_selected) {
                        self.selected = idx;
                        self.clamp_selection();
                    }
                    self.search_query.clear();
                    self.search_matches.clear();
                    self.mode = Mode::Normal;
                }
                KeyCode::Backspace => {
                    self.search_query.pop();
                    self.update_search();
                }
                KeyCode::Down => {
                    if self.search_selected + 1 < self.search_matches.len() {
                        self.search_selected += 1;
                    }
                }
                KeyCode::Up => {
                    if self.search_selected > 0 {
                        self.search_selected -= 1;
                    }
                }
                KeyCode::Char(c) if plain_text_key => {
                    self.search_query.push(c);
                    self.update_search();
                }
                _ => {}
            },
            Mode::Command(input) => match code {
                KeyCode::Esc => {
                    self.mode = Mode::Normal;
                }
                KeyCode::Enter => {
                    let cmd = input.clone();
                    self.mode = Mode::Normal;
                    self.execute_command(&cmd);
                }
                KeyCode::Backspace => {
                    input.pop();
                }
                KeyCode::Char(c) if plain_text_key => {
                    input.push(c);
                }
                _ => {}
            },
            Mode::ShellInput(input) => match code {
                KeyCode::Esc => {
                    self.mode = Mode::Normal;
                }
                KeyCode::Enter => {
                    let cmd = input.clone();
                    self.mode = Mode::Normal;
                    self.run_shell_command(&cmd);
                }
                KeyCode::Backspace => {
                    input.pop();
                }
                KeyCode::Char(c) if plain_text_key => {
                    input.push(c);
                }
                _ => {}
            },
            Mode::ShellOutput(_) => match code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    self.mode = Mode::Normal;
                }
                KeyCode::Char('j') | KeyCode::Down => {
                    self.shell_scroll = self.shell_scroll.saturating_add(1);
                }
                KeyCode::Char('k') | KeyCode::Up if self.shell_scroll > 0 => {
                    self.shell_scroll -= 1;
                }
                _ => {}
            },
            Mode::FileViewer => match code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    self.mode = Mode::Normal;
                }
                KeyCode::Char('j') | KeyCode::Down => {
                    self.file_viewer_scroll = self
                        .file_viewer_scroll
                        .saturating_add(1)
                        .min(self.file_viewer_content.len().saturating_sub(1));
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    if self.file_viewer_scroll > 0 {
                        self.file_viewer_scroll -= 1;
                    }
                }
                KeyCode::Char('d') if modifiers.contains(KeyModifiers::CONTROL) => {
                    let half_page = (self.file_viewer_height / 2).max(1);
                    self.file_viewer_scroll = self
                        .file_viewer_scroll
                        .saturating_add(half_page)
                        .min(self.file_viewer_content.len().saturating_sub(1));
                }
                KeyCode::Char('u') if modifiers.contains(KeyModifiers::CONTROL) => {
                    let half_page = (self.file_viewer_height / 2).max(1);
                    self.file_viewer_scroll = self.file_viewer_scroll.saturating_sub(half_page);
                }
                KeyCode::Char('g') if modifiers == KeyModifiers::NONE => {
                    self.file_viewer_scroll = 0;
                }
                KeyCode::Char('G') => {
                    self.file_viewer_scroll = self.file_viewer_content.len().saturating_sub(1);
                }
                _ => {}
            },
            Mode::FuzzyFinder(query) => match code {
                KeyCode::Esc => {
                    self.mode = Mode::Normal;
                }
                KeyCode::Enter => {
                    let selected_path = self
                        .fuzzy_finder_matches
                        .get(self.fuzzy_finder_selected)
                        .and_then(|&idx| self.fuzzy_finder_paths.get(idx))
                        .cloned();
                    if let Some(path) = selected_path {
                        if std::fs::symlink_metadata(&path).is_err() {
                            self.set_status(format!("Path no longer exists: {}", path.display()));
                        } else if path.is_dir() {
                            self.current_dir = path;
                            self.refresh();
                            self.selected = 0;
                        } else if let Some(parent) = path.parent() {
                            let file_name =
                                path.file_name().map(|n| n.to_string_lossy().to_string());
                            self.current_dir = parent.to_path_buf();
                            self.refresh();
                            if let Some(name) = &file_name
                                && !self.files.iter().any(|(n, _)| n == name)
                            {
                                self.filter_ext = None;
                                self.show_hidden = true;
                                self.refresh();
                            }
                            if let Some(name) = &file_name
                                && let Some(pos) = self.files.iter().position(|(n, _)| n == name)
                            {
                                self.selected = pos;
                            }
                        }
                    }
                    self.mode = Mode::Normal;
                }
                KeyCode::Backspace => {
                    query.pop();
                    self.update_fuzzy_finder();
                }
                KeyCode::Down => {
                    if self.fuzzy_finder_selected + 1 < self.fuzzy_finder_matches.len() {
                        self.fuzzy_finder_selected += 1;
                    }
                }
                KeyCode::Up => {
                    if self.fuzzy_finder_selected > 0 {
                        self.fuzzy_finder_selected -= 1;
                    }
                }
                KeyCode::Char(c) if plain_text_key => {
                    query.push(c);
                    self.update_fuzzy_finder();
                }
                _ => {}
            },
            Mode::Bookmarks => match code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    self.mode = Mode::Normal;
                }
                KeyCode::Enter => {
                    self.jump_to_bookmark(self.bookmark_selected);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if self.bookmark_selected + 1 < self.config.bookmarks.len() {
                        self.bookmark_selected += 1;
                    }
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    if self.bookmark_selected > 0 {
                        self.bookmark_selected -= 1;
                    }
                }
                KeyCode::Char('d') => {
                    self.remove_bookmark(self.bookmark_selected);
                }
                _ => {}
            },
            Mode::Normal => self.handle_normal_key(code, &key, modifiers),
        }
    }

    fn handle_normal_key(&mut self, code: KeyCode, key: &KeyCodeChar, modifiers: KeyModifiers) {
        let cfg = &self.config;

        // Handle g-pending chord (gg)
        if self.g_pending {
            self.g_pending = false;
            if code == KeyCode::Char('g') && modifiers == KeyModifiers::NONE {
                self.selected = 0;
                return;
            }
            // Fall through for other keys
        }

        let ctrl_page_scroll = matches!(code, KeyCode::Char('d') | KeyCode::Char('u'))
            && modifiers.contains(KeyModifiers::CONTROL);
        if !ctrl_page_scroll
            && (modifiers.contains(KeyModifiers::CONTROL) || modifiers.contains(KeyModifiers::ALT))
        {
            return;
        }

        // Quit
        if matches!(code, KeyCode::Char('q') | KeyCode::Esc)
            || config::key_matches(&cfg.keys.quit, key)
        {
            self.should_quit = true;
            return;
        }

        // Navigation
        if matches!(code, KeyCode::Down | KeyCode::Char('j'))
            || config::key_matches(&cfg.keys.down, key)
        {
            if self.selected + 1 < self.files.len() {
                self.selected += 1;
            }
            return;
        }
        if matches!(code, KeyCode::Up | KeyCode::Char('k'))
            || config::key_matches(&cfg.keys.up, key)
        {
            if self.selected > 0 {
                self.selected -= 1;
            }
            return;
        }
        if matches!(code, KeyCode::Right | KeyCode::Char('l') | KeyCode::Enter)
            || config::key_matches(&cfg.keys.right, key)
        {
            if let Some((name, is_dir)) = self.files.get(self.selected) {
                let path = self.current_dir.join(name);
                if *is_dir {
                    self.current_dir = path;
                    self.refresh();
                    self.selected = 0;
                }
            }
            return;
        }
        if matches!(code, KeyCode::Left | KeyCode::Char('h'))
            || config::key_matches(&cfg.keys.left, key)
        {
            if let Some(parent) = self.current_dir.parent() {
                self.current_dir = parent.to_path_buf();
                self.refresh();
                self.selected = 0;
            }
            return;
        }

        // Vim-style gg / G
        if config::key_matches(&cfg.keys.top, key) {
            self.selected = 0;
            self.g_pending = false;
            return;
        }
        if code == KeyCode::Char('g') && modifiers == KeyModifiers::NONE {
            self.g_pending = true;
            return;
        }
        if code == KeyCode::Char('G') || config::key_matches(&cfg.keys.bottom, key) {
            if !self.files.is_empty() {
                self.selected = self.files.len() - 1;
            }
            return;
        }

        // Ctrl+d / Ctrl+u half-page scroll
        if code == KeyCode::Char('d') && modifiers.contains(KeyModifiers::CONTROL) {
            let half_page = (self.list_height / 2).max(1) as usize;
            self.selected = (self.selected + half_page).min(self.files.len().saturating_sub(1));
            return;
        }
        if code == KeyCode::Char('u') && modifiers.contains(KeyModifiers::CONTROL) {
            let half_page = (self.list_height / 2).max(1) as usize;
            self.selected = self.selected.saturating_sub(half_page);
            return;
        }

        if code == KeyCode::Char('~') || config::key_matches(&cfg.keys.home, key) {
            if let Some(home) = dirs::home_dir() {
                self.current_dir = home;
                self.refresh();
                self.selected = 0;
            }
            return;
        }
        if code == KeyCode::Char('.') || config::key_matches(&cfg.keys.toggle_hidden, key) {
            self.show_hidden = !self.show_hidden;
            self.refresh();
            return;
        }

        // Search
        if code == KeyCode::Char('/') || config::key_matches(&cfg.keys.search, key) {
            self.mode = Mode::Search;
            self.search_query.clear();
            self.search_matches.clear();
            self.search_selected = 0;
            return;
        }

        if code == KeyCode::Char('v') {
            self.open_file_viewer();
            return;
        }

        if code == KeyCode::Char('?') {
            self.open_fuzzy_finder();
            return;
        }

        if code == KeyCode::Char('!') {
            self.shell_input.clear();
            self.mode = Mode::ShellInput(String::new());
            return;
        }

        if code == KeyCode::Char('b') && modifiers == KeyModifiers::NONE {
            self.add_bookmark();
            return;
        }

        if code == KeyCode::Char('B') {
            self.bookmark_selected = 0;
            self.mode = Mode::Bookmarks;
            return;
        }

        // Command palette
        if code == KeyCode::Char(':') {
            self.mode = Mode::Command(String::new());
            return;
        }

        // Batch selection toggle with Space
        if code == KeyCode::Char(' ') {
            if self.selected_indices.contains(&self.selected) {
                self.selected_indices.remove(&self.selected);
            } else if self.selected < self.files.len() {
                self.selected_indices.insert(self.selected);
            }
            return;
        }

        // File operations
        if code == KeyCode::Char('c') || config::key_matches(&cfg.keys.copy, key) {
            self.perform_batch_operation(Operation::Copy);
            return;
        }
        if code == KeyCode::Char('m') || config::key_matches(&cfg.keys.r#move, key) {
            self.perform_batch_operation(Operation::Move);
            return;
        }
        if code == KeyCode::Char('p') {
            self.perform_paste();
            return;
        }
        if code == KeyCode::Char('d') || config::key_matches(&cfg.keys.delete, key) {
            self.perform_delete();
            return;
        }
        if (code == KeyCode::Char('r') || config::key_matches(&cfg.keys.rename, key))
            && let Some(name) = self.selected_name().cloned()
        {
            self.rename_input = name.clone();
            self.mode = Mode::Rename(name);
            return;
        }

        // Batch rename with Shift+R
        if code == KeyCode::Char('R') {
            if self.selected_indices.is_empty() && self.selected < self.files.len() {
                // No batch selection: select current item
                self.selected_indices.insert(self.selected);
            }
            if !self.selected_indices.is_empty() {
                self.batch_rename_input.clear();
                self.mode = Mode::BatchRename;
            } else {
                self.set_status("No items selected for batch rename".to_string());
            }
        }
    }

    fn selected_indices_in_order(&self) -> Vec<usize> {
        let mut indices: Vec<usize> = if self.selected_indices.is_empty() {
            vec![self.selected]
        } else {
            self.selected_indices.iter().copied().collect()
        };
        indices.sort_unstable();
        indices.dedup();
        indices
    }

    fn perform_batch_operation(&mut self, op: Operation) {
        let indices = self.selected_indices_in_order();

        let mut items = Vec::new();
        for idx in indices {
            if let Some((name, _)) = self.files.get(idx) {
                let path = self.current_dir.join(name);
                items.push((path, op.clone()));
            }
        }

        if items.is_empty() {
            self.set_status("No items selected".to_string());
            return;
        }

        let op_name = match op {
            Operation::Copy => "Copied",
            Operation::Move => "Cut",
        };
        self.clipboard = items;
        self.selected_indices.clear();
        let count = self.clipboard.len();
        self.set_status(format!(
            "{} {} item(s) to clipboard. Press 'p' to paste.",
            op_name, count
        ));
    }

    fn perform_paste(&mut self) {
        if self.clipboard.is_empty() {
            self.set_status("Clipboard empty".to_string());
            return;
        }

        self.pending_overwrites.clear();
        let mut overwritten = Vec::new();
        let mut skipped_same_path = 0usize;
        let clipboard: Vec<(PathBuf, Operation)> = self.clipboard.clone();
        for (src, op) in &clipboard {
            let Some(name) = src.file_name().map(|n| n.to_string_lossy().to_string()) else {
                continue;
            };
            let dst = self.current_dir.join(&name);
            let same_path = match (src.canonicalize(), dst.canonicalize()) {
                (Ok(a), Ok(b)) => a == b,
                _ => src == &dst,
            };
            if same_path {
                skipped_same_path += 1;
            } else if std::fs::symlink_metadata(&dst).is_ok() {
                overwritten.push((src.clone(), dst, op.clone()));
            } else {
                self.execute_paste(src, &dst, op.clone());
            }
        }

        if let Some((src, dst, op)) = overwritten.first().cloned() {
            self.pending_overwrites
                .extend(overwritten.into_iter().skip(1));
            self.mode = Mode::Confirm(ConfirmAction::Overwrite(src, dst, op));
        } else {
            self.clipboard.clear();
            self.mode = Mode::Normal;
            if skipped_same_path > 0 {
                self.set_status(format!(
                    "Skipped {} item(s): source and destination are the same",
                    skipped_same_path
                ));
            }
        }
    }

    fn perform_delete(&mut self) {
        let indices = self.selected_indices_in_order();

        let paths: Vec<PathBuf> = indices
            .iter()
            .filter_map(|&idx| {
                self.files
                    .get(idx)
                    .map(|(name, _)| self.current_dir.join(name))
            })
            .collect();

        if paths.is_empty() {
            self.set_status("No items to delete".to_string());
            return;
        }

        if paths.len() == 1 {
            self.mode = Mode::Confirm(ConfirmAction::Delete(paths.into_iter().next().unwrap()));
        } else {
            self.mode = Mode::Confirm(ConfirmAction::DeleteBatch(paths));
        }
    }

    fn perform_batch_rename(&mut self, pattern: &str) {
        let mut indices: Vec<usize> = self.selected_indices.iter().copied().collect();
        indices.sort_unstable();
        indices.dedup();
        indices.retain(|&idx| idx < self.files.len());
        if indices.is_empty() {
            self.set_status("No items selected".to_string());
            return;
        }

        let count = indices.len();
        let new_names = files::generate_sequential_names(pattern, count);

        let mut renames = Vec::with_capacity(count);
        for (idx, new_name) in indices.iter().zip(new_names) {
            if let Some((old_name, _)) = self.files.get(*idx) {
                if !is_valid_item_name(&new_name) {
                    self.set_status(format!("Invalid name generated: {}", new_name));
                    return;
                }
                renames.push((old_name.clone(), new_name));
            }
        }

        match files::batch_rename(&self.current_dir, &renames) {
            Ok((success, failed)) => {
                self.set_status(format!("Renamed {} item(s), {} failed", success, failed));
                self.selected_indices.clear();
                self.refresh();
            }
            Err(e) => {
                self.set_status(files::format_err(e));
            }
        }
    }

    fn get_selected_paths(&self) -> Vec<PathBuf> {
        let indices = self.selected_indices_in_order();
        indices
            .iter()
            .filter_map(|&idx| {
                self.files
                    .get(idx)
                    .map(|(name, _)| self.current_dir.join(name))
            })
            .collect()
    }

    fn execute_command(&mut self, cmd: &str) {
        let trimmed = cmd.trim();
        if trimmed.is_empty() {
            return;
        }
        let verb_end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
        let verb = &trimmed[..verb_end];
        let rest = trimmed[verb_end..].trim_start();
        let parts: Vec<&str> = trimmed.split_whitespace().collect();

        match verb {
            "quit" | "q" => self.should_quit = true,
            "reload" | "r" => {
                self.refresh();
                self.set_status("Directory reloaded".to_string());
            }
            "hidden" | "h" => {
                self.show_hidden = !self.show_hidden;
                self.refresh();
            }
            "theme" | "t" => {
                if parts.len() < 2 {
                    let names: Vec<String> = self.themes.iter().map(|(n, _)| n.clone()).collect();
                    if names.is_empty() {
                        self.set_status("No themes available".to_string());
                    } else {
                        self.set_status(format!("Available themes: {}", names.join(", ")));
                    }
                    return;
                }
                let theme_name = parts[1];
                if let Some((_, theme_config)) = self.themes.iter().find(|(n, _)| n == theme_name) {
                    self.config.colors = theme_config.colors.clone();
                    self.config.active_theme = Some(theme_name.to_string());
                    config::save_config(&self.config);
                    self.set_status(format!("Theme set to: {}", theme_name));
                } else {
                    self.set_status(format!("Theme not found: {}", theme_name));
                }
            }
            "clear" | "cls" => {
                self.selected_indices.clear();
                self.clipboard.clear();
                self.set_status("Selection and clipboard cleared".to_string());
            }
            "mkdir" => {
                if parts.len() != 2 {
                    self.set_status("Usage: :mkdir <name>".to_string());
                    return;
                }
                let name = parts[1];
                if !is_valid_item_name(name) {
                    self.set_status("Invalid directory name".to_string());
                    return;
                }
                let path = self.current_dir.join(name);
                match files::create_dir(&path) {
                    Ok(()) => {
                        self.set_status(format!("Created directory: {}", name));
                        self.refresh();
                    }
                    Err(e) => self.set_status(files::format_err(e)),
                }
            }
            "touch" => {
                if parts.len() != 2 {
                    self.set_status("Usage: :touch <name>".to_string());
                    return;
                }
                let name = parts[1];
                if !is_valid_item_name(name) {
                    self.set_status("Invalid file name".to_string());
                    return;
                }
                let path = self.current_dir.join(name);
                match files::touch_file(&path) {
                    Ok(()) => {
                        self.set_status(format!("Created file: {}", name));
                        self.refresh();
                    }
                    Err(e) => self.set_status(files::format_err(e)),
                }
            }
            "open" | "o" => {
                if let Some(path) = self.selected_path() {
                    match files::open_item(&path) {
                        Ok(()) => self.set_status(format!("Opened: {}", path.display())),
                        Err(e) => self.set_status(files::format_err(e)),
                    }
                } else {
                    self.set_status("No file selected".to_string());
                }
            }
            "sort" | "s" => {
                if parts.len() < 2 {
                    self.set_status("Usage: :sort <name|size|modified>".to_string());
                    return;
                }
                self.sort_by = match parts[1] {
                    "name" | "n" => SortBy::Name,
                    "size" | "sz" => SortBy::Size,
                    "modified" | "m" | "time" | "t" => SortBy::Modified,
                    _ => {
                        self.set_status(format!("Unknown sort mode: {}", parts[1]));
                        return;
                    }
                };
                self.refresh();
                self.set_status(format!("Sorted by: {}", parts[1]));
            }
            "filter" | "f" => {
                if parts.len() < 2 {
                    self.filter_ext = None;
                    self.refresh();
                    self.set_status("Filter cleared".to_string());
                    return;
                }
                let ext = parts[1].trim_start_matches('.');
                if ext.is_empty() {
                    self.filter_ext = None;
                    self.refresh();
                    self.set_status("Filter cleared".to_string());
                    return;
                }
                self.filter_ext = Some(ext.to_string());
                self.refresh();
                self.set_status(format!("Filtered by: .{}", ext));
            }
            "batchrename" | "br" => {
                if rest.is_empty() {
                    self.set_status("Usage: :batchrename <pattern>".to_string());
                    return;
                }
                let pattern = rest;
                if self.selected_indices.is_empty() && self.selected < self.files.len() {
                    self.selected_indices.insert(self.selected);
                }
                self.perform_batch_rename(pattern);
            }
            "zip" => {
                if parts.len() != 2 {
                    self.set_status("Usage: :zip <name>".to_string());
                    return;
                }
                let stem = parts[1].strip_suffix(".zip").unwrap_or(parts[1]);
                if !is_valid_item_name(stem) {
                    self.set_status("Invalid archive name".to_string());
                    return;
                }
                let name = format!("{}.zip", stem);
                let paths = self.get_selected_paths();
                if paths.is_empty() {
                    self.set_status("No items selected".to_string());
                    return;
                }
                let output = self.current_dir.join(&name);
                match files::create_zip_archive(&paths, &output) {
                    Ok(()) => {
                        self.set_status(format!("Created archive: {}", name));
                        self.refresh();
                    }
                    Err(e) => self.set_status(files::format_err(e)),
                }
            }
            "tar" => {
                if parts.len() != 2 {
                    self.set_status("Usage: :tar <name>".to_string());
                    return;
                }
                let stem = parts[1].strip_suffix(".tar.gz").unwrap_or(parts[1]);
                if !is_valid_item_name(stem) {
                    self.set_status("Invalid archive name".to_string());
                    return;
                }
                let name = format!("{}.tar.gz", stem);
                let paths = self.get_selected_paths();
                if paths.is_empty() {
                    self.set_status("No items selected".to_string());
                    return;
                }
                let output = self.current_dir.join(&name);
                match files::create_tar_archive(&paths, &output) {
                    Ok(()) => {
                        self.set_status(format!("Created archive: {}", name));
                        self.refresh();
                    }
                    Err(e) => self.set_status(files::format_err(e)),
                }
            }
            "extract" | "x" => {
                if let Some(path) = self.selected_path() {
                    if !files::is_archive_file(&path) {
                        self.set_status("Selected file is not an archive".to_string());
                        return;
                    }
                    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                    if !is_valid_item_name(stem) {
                        self.set_status("Invalid archive name".to_string());
                        return;
                    }
                    let output_dir = self.current_dir.join(stem);
                    match files::extract_archive(&path, &output_dir) {
                        Ok(()) => {
                            self.set_status(format!("Extracted to: {}", output_dir.display()));
                            self.refresh();
                        }
                        Err(e) => self.set_status(files::format_err(e)),
                    }
                } else {
                    self.set_status("No archive selected".to_string());
                }
            }
            "find" => {
                self.open_fuzzy_finder();
            }
            "shell" | "sh" => {
                self.run_shell_command(rest);
            }
            "bookmark" | "bm" => {
                self.bookmark_selected = 0;
                self.mode = Mode::Bookmarks;
            }
            "bookmark-add" | "ba" => {
                self.add_bookmark();
            }
            _ => {
                self.set_status(format!("Unknown command: {}", verb));
            }
        }
    }

    fn update_search(&mut self) {
        let matcher = SkimMatcherV2::default();
        let query = self.search_query.to_lowercase();
        self.search_matches = self
            .files
            .iter()
            .enumerate()
            .filter_map(|(i, (name, _))| {
                matcher.fuzzy_match(&name.to_lowercase(), &query).map(|_| i)
            })
            .collect();
        self.search_selected = 0;
    }

    fn perform_rename(&mut self, old: &str, new: &str) {
        if new == old {
            return;
        }
        if !is_valid_item_name(new) {
            self.set_status("Invalid name".to_string());
            return;
        }
        if std::fs::symlink_metadata(self.current_dir.join(new)).is_ok() {
            self.set_status(format!("Destination already exists: {}", new));
            return;
        }
        if let Err(e) = files::rename_item(&self.current_dir, old, new) {
            self.set_status(files::format_err(e));
        } else {
            self.set_status(format!("Renamed '{}' -> '{}'", old, new));
            self.refresh();
            if let Some(pos) = self.files.iter().position(|(n, _)| n == new) {
                self.selected = pos;
            }
        }
    }

    fn execute_confirm(&mut self, action: ConfirmAction) {
        match action {
            ConfirmAction::Delete(path) => {
                if let Err(e) = files::delete_item(&path) {
                    self.set_status(files::format_err(e));
                } else {
                    self.set_status(format!("Deleted {}", path.display()));
                    self.refresh();
                }
            }
            ConfirmAction::DeleteBatch(paths) => {
                let total = paths.len();
                let mut success = 0;
                let mut failed = 0;
                for (i, path) in paths.iter().enumerate() {
                    if files::delete_item(path).is_err() {
                        failed += 1;
                    } else {
                        success += 1;
                    }
                    // Update progress every few items
                    if i % 5 == 0 || i == total - 1 {
                        self.set_status(format!("Deleting... {}/{}", i + 1, total));
                    }
                }
                self.set_status(format!("Deleted {} item(s), {} failed", success, failed));
                self.selected_indices.clear();
                self.refresh();
            }
            ConfirmAction::Overwrite(src, dst, op) => {
                let dst_is_dir = std::fs::symlink_metadata(&dst)
                    .map(|m| m.is_dir())
                    .unwrap_or(false);
                if !dst_is_dir && let Err(e) = std::fs::remove_file(&dst) {
                    self.set_status(files::format_err(e));
                    return;
                }
                self.execute_paste(&src, &dst, op);
            }
        }
    }

    fn execute_paste(&mut self, src: &Path, dst: &Path, op: Operation) {
        match op {
            Operation::Copy => {
                if let Err(e) = files::copy_item(src, dst) {
                    self.set_status(files::format_err(e));
                } else {
                    self.set_status(format!("Copied {}", src.display()));
                    self.refresh();
                }
            }
            Operation::Move => {
                if let Err(e) = files::move_item(src, dst) {
                    self.set_status(files::format_err(e));
                } else {
                    self.set_status(format!("Moved {}", src.display()));
                    self.refresh();
                }
            }
        }
    }

    fn draw(&mut self, f: &mut ratatui::Frame) {
        let main_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(0), Constraint::Length(1)])
            .split(f.area());

        let body_area = main_chunks[0];
        let status_area = main_chunks[1];

        let body_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(40), Constraint::Percentage(60)])
            .split(body_area);

        // Update list height for page scrolling
        self.list_height = body_chunks[0].height.saturating_sub(2);

        let dir_color = parse_color(&self.config.colors.directory);
        let file_color = parse_color(&self.config.colors.file);
        let border_color = parse_color(&self.config.colors.border);
        let highlight = config::highlight_style(&self.config);
        let select_color = Color::Rgb(255, 105, 180); // hot pink for batch selection

        // File list
        let items: Vec<ListItem> = self
            .files
            .iter()
            .enumerate()
            .map(|(i, (name, is_dir))| {
                let is_match = if let Mode::Search = self.mode {
                    self.search_matches.get(self.search_selected) == Some(&i)
                        && !self.search_query.is_empty()
                } else {
                    false
                };

                let is_selected = self.selected_indices.contains(&i);

                let style = if i == self.selected || is_match {
                    highlight
                } else if is_selected {
                    Style::default()
                        .fg(select_color)
                        .add_modifier(Modifier::BOLD)
                } else if *is_dir {
                    Style::default().fg(dir_color)
                } else {
                    Style::default().fg(file_color)
                };

                let prefix = if is_selected {
                    "▸ "
                } else if *is_dir {
                    "📁 "
                } else {
                    "📄 "
                };

                ListItem::new(format!("{}{}", prefix, name)).style(style)
            })
            .collect();

        let list_title = match &self.mode {
            Mode::Search => format!("VHS-86 — search: {}", self.search_query),
            Mode::Command(cmd) => format!("VHS-86 — :{}", cmd),
            Mode::ShellInput(cmd) => format!("VHS-86 — shell: {}", cmd),
            Mode::FuzzyFinder(query) => format!("VHS-86 — find: {}", query),
            _ => {
                let selected_count = self.selected_indices.len();
                let filter_info = self
                    .filter_ext
                    .as_ref()
                    .map(|e| format!(" | filter: .{}", e))
                    .unwrap_or_default();
                if selected_count > 0 {
                    format!("VHS-86 [{} selected]{}", selected_count, filter_info)
                } else {
                    format!("VHS-86{}", filter_info)
                }
            }
        };

        let list = List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .title(list_title)
                .border_style(Style::default().fg(border_color)),
        );
        let search_target = match &self.mode {
            Mode::Search if !self.search_query.is_empty() => {
                self.search_matches.get(self.search_selected).copied()
            }
            _ => None,
        };
        let list_selection = search_target.or_else(|| {
            if self.files.is_empty() {
                None
            } else {
                Some(self.selected.min(self.files.len() - 1))
            }
        });
        let mut list_state = ListState::default().with_selected(list_selection);
        f.render_stateful_widget(list, body_chunks[0], &mut list_state);

        // Preview pane
        let preview_area = body_chunks[1];
        let preview_block = Block::default()
            .borders(Borders::ALL)
            .title("Preview")
            .border_style(Style::default().fg(border_color));

        // Try to render image preview first
        let mut image_rendered = false;
        if let Some(ref mut state) = self.image_state {
            let inner = preview_block.inner(preview_area);
            if inner.width > 0 && inner.height > 0 {
                let img_widget = StatefulImage::default();
                f.render_stateful_widget(img_widget, inner, state);
                let _ = state.last_encoding_result();
                image_rendered = true;
            }
        }

        if !image_rendered {
            let preview = if let Some((name, is_dir)) = self.files.get(self.selected) {
                let path = self.current_dir.join(name);
                if *is_dir {
                    Paragraph::new(format!("Directory: {}", path.display()))
                } else if files::is_image_file(&path) {
                    match image::image_dimensions(&path) {
                        Ok((w, h)) => Paragraph::new(format!(
                            "🖼️  Image: {}\nDimensions: {}x{} pixels",
                            name, w, h
                        )),
                        Err(_) => Paragraph::new(format!(
                            "🖼️  Image: {} (unable to read dimensions)",
                            name
                        )),
                    }
                } else {
                    match read_preview_text(&path) {
                        Some(content) => Paragraph::new(content),
                        None => Paragraph::new("Binary file"),
                    }
                }
            } else {
                Paragraph::new("Empty")
            };
            let preview = preview.block(preview_block);
            f.render_widget(preview, preview_area);
        } else {
            // Render empty block for image (image was rendered directly)
            f.render_widget(preview_block, preview_area);
        }

        // Status line
        let status_text = if let Some((msg, _)) = &self.status_message {
            msg.clone()
        } else {
            let selected_info = if !self.selected_indices.is_empty() {
                format!(" | {} selected", self.selected_indices.len())
            } else {
                String::new()
            };
            let sort_info = format!(" | sort: {:?}", self.sort_by).to_ascii_lowercase();
            format!(
                "{} | {} items{}{} | hidden: {}",
                self.current_dir.display(),
                self.files.len(),
                selected_info,
                sort_info,
                if self.show_hidden { "on" } else { "off" }
            )
        };
        let status_color = parse_color(&self.config.colors.status);
        let status = Paragraph::new(status_text).style(
            Style::default()
                .fg(status_color)
                .add_modifier(Modifier::BOLD),
        );
        f.render_widget(status, status_area);

        // Modal overlays
        match &self.mode {
            Mode::Rename(_) => self.draw_input_box(f, "Rename", &self.rename_input),
            Mode::BatchRename => self.draw_input_box(
                f,
                "Batch Rename (pattern: vacation_{:03}.jpg)",
                &self.batch_rename_input,
            ),
            Mode::ShellInput(input) => self.draw_input_box(f, "Shell Command", input),
            Mode::ShellOutput(output) => self.draw_shell_output(f, output),
            Mode::FileViewer => {
                let area = centered_rect(90, 85, f.area());
                self.file_viewer_height = area.height.saturating_sub(2) as usize;
                self.draw_file_viewer(f);
            }
            Mode::FuzzyFinder(_) => self.draw_fuzzy_finder(f),
            Mode::Bookmarks => self.draw_bookmarks(f),
            Mode::Confirm(ConfirmAction::Delete(path)) => {
                self.draw_confirm_box(f, &format!("Delete {}? [y/N]", path.display()))
            }
            Mode::Confirm(ConfirmAction::DeleteBatch(paths)) => {
                self.draw_confirm_box(f, &format!("Delete {} items? [y/N]", paths.len()))
            }
            Mode::Confirm(ConfirmAction::Overwrite(_, dst, _)) => {
                self.draw_confirm_box(f, &format!("Overwrite {}? [y/N]", dst.display()))
            }
            Mode::Command(cmd) => {
                self.draw_command_box(f, cmd);
            }
            _ => {}
        }
    }

    fn draw_input_box(&self, f: &mut ratatui::Frame, title: &str, content: &str) {
        let area = centered_rect(50, 20, f.area());
        f.render_widget(Clear, area);
        let input = Paragraph::new(content.to_string())
            .wrap(Wrap { trim: false })
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(title)
                    .border_style(Style::default().fg(Color::Magenta)),
            );
        f.render_widget(input, area);
    }

    fn draw_confirm_box(&self, f: &mut ratatui::Frame, message: &str) {
        let area = centered_rect(60, 20, f.area());
        f.render_widget(Clear, area);
        let confirm = Paragraph::new(message.to_string())
            .wrap(Wrap { trim: false })
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("Confirm")
                    .border_style(Style::default().fg(Color::Red)),
            );
        f.render_widget(confirm, area);
    }

    fn draw_command_box(&self, f: &mut ratatui::Frame, cmd: &str) {
        let area = centered_rect(70, 25, f.area());
        f.render_widget(Clear, area);

        let help_text = format!(
            "Command: {}\n\nAvailable commands:\n\
             \u{0020} :quit / :q          — exit\n\
             \u{0020} :reload / :r        — reload directory\n\
             \u{0020} :hidden / :h        — toggle hidden files\n\
             \u{0020} :theme <name>       — switch theme\n\
             \u{0020} :clear              — clear selection\n\
             \u{0020} :mkdir <name>       — create directory\n\
             \u{0020} :touch <name>       — create empty file\n\
             \u{0020} :open / :o          — open selected file\n\
             \u{0020} :sort <name|size|modified> — sort files\n\
             \u{0020} :filter <ext>       — filter by extension\n\
             \u{0020} :batchrename <pat>  — batch rename selected\n\
             \u{0020} :zip <name>         — create zip archive\n\
             \u{0020} :tar <name>         — create tar.gz archive\n\
             \u{0020} :extract / :x       — extract selected archive\n\
             \u{0020} :find / :f          — recursive fuzzy finder\n\
             \u{0020} :shell <cmd>        — run shell command\n\
             \u{0020} :bookmark / :bm     — list bookmarks\n\
             \u{0020} :bookmark-add / :ba — add current dir to bookmarks",
            cmd
        );

        let command_widget = Paragraph::new(help_text).wrap(Wrap { trim: false }).block(
            Block::default()
                .borders(Borders::ALL)
                .title("Command Palette")
                .border_style(Style::default().fg(Color::Cyan)),
        );
        f.render_widget(command_widget, area);
    }

    fn draw_shell_output(&self, f: &mut ratatui::Frame, output: &str) {
        let area = centered_rect(85, 70, f.area());
        f.render_widget(Clear, area);

        let lines: Vec<&str> = output.lines().collect();
        let view_height = area.height.saturating_sub(2) as usize;
        let max_scroll = lines.len().saturating_sub(view_height);
        let scroll = self.shell_scroll.min(max_scroll);
        let visible: Vec<String> = lines
            .iter()
            .skip(scroll)
            .take(view_height)
            .map(|l| l.to_string())
            .collect();

        let content = visible.join("\n");
        let paragraph = Paragraph::new(content).wrap(Wrap { trim: false }).block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(
                    "Shell Output ({} lines, scroll: {})",
                    lines.len(),
                    scroll
                ))
                .border_style(Style::default().fg(Color::Green)),
        );
        f.render_widget(paragraph, area);
    }

    fn draw_file_viewer(&self, f: &mut ratatui::Frame) {
        let area = centered_rect(90, 85, f.area());
        f.render_widget(Clear, area);

        let view_height = area.height.saturating_sub(2) as usize;
        let max_scroll = self.file_viewer_content.len().saturating_sub(view_height);
        let scroll = self.file_viewer_scroll.min(max_scroll);
        let visible: Vec<ratatui::text::Line> = self
            .file_viewer_content
            .iter()
            .skip(scroll)
            .take(view_height)
            .map(|(text, style)| ratatui::text::Line::styled(text.clone(), *style))
            .collect();

        let paragraph = Paragraph::new(ratatui::text::Text::from(visible)).block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(
                    "{} ({} lines, scroll: {})",
                    self.file_viewer_title,
                    self.file_viewer_content.len(),
                    scroll
                ))
                .border_style(Style::default().fg(Color::Cyan)),
        );
        f.render_widget(paragraph, area);
    }

    fn draw_fuzzy_finder(&self, f: &mut ratatui::Frame) {
        let area = centered_rect(80, 70, f.area());
        f.render_widget(Clear, area);

        let query = match &self.mode {
            Mode::FuzzyFinder(q) => q.clone(),
            _ => String::new(),
        };

        let items: Vec<ListItem> = self
            .fuzzy_finder_matches
            .iter()
            .enumerate()
            .filter_map(|(i, &idx)| {
                let path = self.fuzzy_finder_paths.get(idx)?;
                let display = path
                    .strip_prefix(&self.current_dir)
                    .unwrap_or(path)
                    .to_string_lossy()
                    .to_string();
                let style = if i == self.fuzzy_finder_selected {
                    Style::default()
                        .bg(Color::Magenta)
                        .fg(Color::Black)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                Some(ListItem::new(display).style(style))
            })
            .collect();

        let list = List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(
                    "Fuzzy Finder: {} ({} matches)",
                    query,
                    self.fuzzy_finder_matches.len()
                ))
                .border_style(Style::default().fg(Color::Yellow)),
        );
        let selected = (self.fuzzy_finder_selected < self.fuzzy_finder_matches.len())
            .then_some(self.fuzzy_finder_selected);
        let mut state = ListState::default().with_selected(selected);
        f.render_stateful_widget(list, area, &mut state);
    }

    fn draw_bookmarks(&self, f: &mut ratatui::Frame) {
        let area = centered_rect(60, 50, f.area());
        f.render_widget(Clear, area);

        if self.config.bookmarks.is_empty() {
            let msg = Paragraph::new(
                "No bookmarks saved.\nPress 'b' in normal mode to bookmark current directory.",
            )
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("Bookmarks")
                    .border_style(Style::default().fg(Color::Cyan)),
            );
            f.render_widget(msg, area);
            return;
        }

        let items: Vec<ListItem> = self
            .config
            .bookmarks
            .iter()
            .enumerate()
            .map(|(i, path)| {
                let style = if i == self.bookmark_selected {
                    Style::default()
                        .bg(Color::Magenta)
                        .fg(Color::Black)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                ListItem::new(format!("{} {}", i + 1, path)).style(style)
            })
            .collect();

        let list = List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!("Bookmarks ({} saved)", self.config.bookmarks.len()))
                .border_style(Style::default().fg(Color::Cyan)),
        );
        let selected = (self.bookmark_selected < self.config.bookmarks.len())
            .then_some(self.bookmark_selected);
        let mut state = ListState::default().with_selected(selected);
        f.render_stateful_widget(list, area, &mut state);
    }
}

const MAX_VIEWER_BYTES: u64 = 1024 * 1024;

fn is_valid_item_name(name: &str) -> bool {
    files::valid_name(name) && name != "." && name != ".."
}

fn read_preview_text(path: &Path) -> Option<String> {
    use std::io::Read;
    const PREVIEW_BYTES: u64 = 8192;

    if !files::is_text_file(path) {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(PREVIEW_BYTES).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).chars().take(2000).collect())
}

/// Compute a centered rectangle with the given percent width/height.
fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(popup_layout[1])[1]
}

fn is_config_file_event(event: &NotifyEvent, config_file: &Path) -> bool {
    event.kind.is_modify() && event.paths.iter().any(|p| p == config_file)
}

fn watch_config_dir(
    dir: &Path,
    config_file: PathBuf,
) -> Option<(RecommendedWatcher, mpsc::Receiver<()>)> {
    let (tx, rx) = mpsc::channel();
    let mut watcher = RecommendedWatcher::new(
        move |res: Result<NotifyEvent, notify::Error>| {
            if let Ok(event) = res
                && is_config_file_event(&event, &config_file)
            {
                let _ = tx.send(());
            }
        },
        NotifyConfig::default(),
    )
    .ok()?;
    watcher.watch(dir, RecursiveMode::NonRecursive).ok()?;
    Some((watcher, rx))
}

fn setup_config_watcher() -> (Option<RecommendedWatcher>, Option<mpsc::Receiver<()>>) {
    if let Some(path) = config::config_path()
        && let Some(parent) = path.parent()
        && let Some((watcher, rx)) = watch_config_dir(parent, path.clone())
    {
        return (Some(watcher), Some(rx));
    }
    (None, None)
}

fn run_app(
    app: &mut App,
    mut draw: impl FnMut(&mut App) -> io::Result<()>,
    mut read_event: impl FnMut() -> io::Result<Event>,
) -> io::Result<()> {
    while !app.should_quit {
        app.clear_status_if_expired();
        app.check_config_reload();
        app.update_image_preview();
        draw(app)?;

        if let Event::Key(key) = read_event()?
            && key.kind == KeyEventKind::Press
        {
            app.handle_key(key.code, key.modifiers);
        }
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let initial_dir = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));

    let mut terminal = setup_terminal()?;
    let _guard = TerminalRestoreGuard;
    let config = config::load_config();
    let mut app = App::new(initial_dir, config);

    run_app(
        &mut app,
        |app| {
            terminal.draw(|f| app.draw(f))?;
            Ok(())
        },
        event::read,
    )
}

struct TerminalRestoreGuard;

impl Drop for TerminalRestoreGuard {
    fn drop(&mut self) {
        let _ = restore_terminal();
    }
}

fn setup_terminal() -> io::Result<Terminal<CrosstermBackend<io::Stdout>>> {
    enable_raw_mode()?;
    let mut stdout = stdout();
    if let Err(e) = stdout.execute(EnterAlternateScreen) {
        let _ = restore_terminal();
        return Err(e);
    }
    match Terminal::new(CrosstermBackend::new(stdout)) {
        Ok(terminal) => Ok(terminal),
        Err(e) => {
            let _ = restore_terminal();
            Err(e)
        }
    }
}

fn restore_terminal() -> io::Result<()> {
    disable_raw_mode()?;
    io::stdout().execute(LeaveAlternateScreen)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn names(listing: &[(String, bool)]) -> Vec<&str> {
        listing.iter().map(|(n, _)| n.as_str()).collect()
    }

    fn test_app(dir: &Path) -> App {
        App {
            current_dir: dir.to_path_buf(),
            files: App::list_files(dir, true, SortBy::Name, None),
            selected: 0,
            show_hidden: true,
            config: Config::default(),
            mode: Mode::Normal,
            clipboard: Vec::new(),
            status_message: None,
            search_query: String::new(),
            search_matches: Vec::new(),
            search_selected: 0,
            rename_input: String::new(),
            selected_indices: HashSet::new(),
            themes: Vec::new(),
            sort_by: SortBy::Name,
            filter_ext: None,
            list_height: 10,
            g_pending: false,
            picker: Picker::halfblocks(),
            image_state: None,
            last_image_path: None,
            batch_rename_input: String::new(),
            file_viewer_content: Vec::new(),
            file_viewer_scroll: 0,
            file_viewer_title: String::new(),
            fuzzy_finder_paths: Vec::new(),
            fuzzy_finder_matches: Vec::new(),
            fuzzy_finder_selected: 0,
            shell_input: String::new(),
            shell_scroll: 0,
            bookmark_selected: 0,
            syntax_set: SyntaxSet::load_defaults_newlines(),
            theme_set: ThemeSet::load_defaults(),
            config_rx: None,
            _config_watcher: None,
            config_last_modified: None,
            should_quit: false,
            pending_overwrites: VecDeque::new(),
            file_viewer_height: 20,
        }
    }

    #[test]
    fn quit_keys_set_should_quit_without_exiting_process() {
        let tmp = TempDir::new().unwrap();
        let mut app = test_app(tmp.path());
        app.handle_key(KeyCode::Char('q'), KeyModifiers::NONE);
        assert!(app.should_quit, "q should request quit, not exit process");

        app.should_quit = false;
        app.handle_key(KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.should_quit, "Esc in normal mode should request quit");

        app.should_quit = false;
        app.config.keys.quit = Some("x".to_string());
        app.handle_key(KeyCode::Char('x'), KeyModifiers::NONE);
        assert!(app.should_quit, "configured quit key should request quit");
    }

    #[test]
    fn quit_commands_set_should_quit_without_exiting_process() {
        let tmp = TempDir::new().unwrap();
        let mut app = test_app(tmp.path());
        app.execute_command("q");
        assert!(app.should_quit);
        app.should_quit = false;
        app.execute_command("quit");
        assert!(app.should_quit);
    }

    #[test]
    fn run_app_loop_stops_on_quit_and_propagates_errors() {
        use crossterm::event::KeyEvent;
        use std::cell::Cell;

        let tmp = TempDir::new().unwrap();
        let mut app = test_app(tmp.path());
        let draws = Cell::new(0);
        let events = [
            Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)),
        ];
        let mut iter = events.into_iter();
        run_app(
            &mut app,
            |_| {
                draws.set(draws.get() + 1);
                Ok(())
            },
            || Ok(iter.next().unwrap()),
        )
        .unwrap();
        assert_eq!(
            draws.get(),
            2,
            "loop must stop drawing once quit is requested"
        );

        app.should_quit = false;
        let result = run_app(
            &mut app,
            |_| Ok(()),
            || Err(io::Error::other("input failure")),
        );
        assert!(
            result.is_err(),
            "input errors must propagate to restore terminal"
        );
    }

    #[test]
    fn paste_onto_itself_never_truncates_or_prompts_overwrite() {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("a.txt");
        fs::write(&file, b"important contents").unwrap();
        let mut app = test_app(tmp.path());

        app.clipboard = vec![(file.clone(), Operation::Copy)];
        app.perform_paste();
        assert!(
            matches!(app.mode, Mode::Normal),
            "pasting onto the same path must not prompt to overwrite itself"
        );
        app.handle_key(KeyCode::Char('y'), KeyModifiers::NONE);
        assert_eq!(fs::read(&file).unwrap(), b"important contents");
        assert!(app.clipboard.is_empty());
    }

    #[test]
    fn paste_prompts_for_every_conflict_and_clears_clipboard_afterwards() {
        let root = TempDir::new().unwrap();
        let src_dir = root.path().join("src");
        let dst_dir = root.path().join("dst");
        fs::create_dir(&src_dir).unwrap();
        fs::create_dir(&dst_dir).unwrap();

        fs::write(src_dir.join("a.txt"), b"new_a").unwrap();
        fs::write(src_dir.join("b.txt"), b"new_b").unwrap();
        fs::write(src_dir.join("c.txt"), b"new_c").unwrap();
        fs::write(dst_dir.join("a.txt"), b"old_a").unwrap();
        fs::write(dst_dir.join("b.txt"), b"old_b").unwrap();

        let mut app = test_app(&dst_dir);
        app.clipboard = vec![
            (src_dir.join("a.txt"), Operation::Copy),
            (src_dir.join("b.txt"), Operation::Copy),
            (src_dir.join("c.txt"), Operation::Copy),
        ];
        app.perform_paste();

        assert_eq!(fs::read(dst_dir.join("c.txt")).unwrap(), b"new_c");
        let mut prompts = 0;
        for _ in 0..5 {
            if matches!(app.mode, Mode::Confirm(_)) {
                prompts += 1;
                app.handle_key(KeyCode::Char('y'), KeyModifiers::NONE);
            }
        }
        assert_eq!(prompts, 2, "every conflicting item must be prompted");
        assert_eq!(fs::read(dst_dir.join("a.txt")).unwrap(), b"new_a");
        assert_eq!(fs::read(dst_dir.join("b.txt")).unwrap(), b"new_b");
        assert!(
            app.clipboard.is_empty(),
            "clipboard must clear after paste finishes"
        );
        assert!(matches!(app.mode, Mode::Normal));

        fs::write(dst_dir.join("a.txt"), b"edited later").unwrap();
        app.perform_paste();
        assert_eq!(fs::read(dst_dir.join("a.txt")).unwrap(), b"edited later");
        assert!(matches!(app.mode, Mode::Normal));
    }

    #[test]
    fn confirm_prompts_require_explicit_confirm_and_ignore_unrelated_keys() {
        let tmp = TempDir::new().unwrap();
        let victim = tmp.path().join("victim.txt");
        fs::write(&victim, b"do not lose").unwrap();
        let mut app = test_app(tmp.path());

        app.perform_delete();
        assert!(matches!(app.mode, Mode::Confirm(_)));
        app.handle_key(KeyCode::Char('j'), KeyModifiers::NONE);
        assert!(
            matches!(app.mode, Mode::Confirm(_)),
            "unrelated keys should not dismiss a confirmation prompt"
        );
        app.handle_key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(
            victim.exists(),
            "Enter on a [y/N] prompt must not confirm deletion"
        );
        assert!(matches!(app.mode, Mode::Normal));

        app.perform_delete();
        app.handle_key(KeyCode::Char('n'), KeyModifiers::NONE);
        assert!(victim.exists());
        assert!(matches!(app.mode, Mode::Normal));

        app.config.keys.confirm = Some("o".to_string());
        app.perform_delete();
        app.handle_key(KeyCode::Char('o'), KeyModifiers::NONE);
        assert!(
            !victim.exists(),
            "configured confirm binding must confirm the action"
        );
        assert!(matches!(app.mode, Mode::Normal));

        fs::write(&victim, b"still here").unwrap();
        app.config.keys.cancel = Some("x".to_string());
        app.perform_delete();
        app.handle_key(KeyCode::Char('x'), KeyModifiers::NONE);
        assert!(victim.exists());
        assert!(matches!(app.mode, Mode::Normal));
    }

    #[cfg(unix)]
    #[test]
    fn paste_to_broken_symlink_prompts_and_does_not_write_through() {
        use std::os::unix::fs::symlink;

        let root = TempDir::new().unwrap();
        let src_dir = root.path().join("src");
        let dst_dir = root.path().join("dst");
        fs::create_dir(&src_dir).unwrap();
        fs::create_dir(&dst_dir).unwrap();
        let missing_target = dst_dir.join("missing_target.txt");
        symlink(&missing_target, dst_dir.join("link.txt")).unwrap();
        let src_file = src_dir.join("link.txt");
        fs::write(&src_file, b"payload").unwrap();

        let mut app = test_app(&dst_dir);
        app.clipboard = vec![(src_file, Operation::Copy)];
        app.perform_paste();
        assert!(
            matches!(app.mode, Mode::Confirm(_)),
            "broken symlink destination must be treated as existing"
        );
        app.handle_key(KeyCode::Char('y'), KeyModifiers::NONE);
        assert!(!missing_target.exists());
        let meta = fs::symlink_metadata(dst_dir.join("link.txt")).unwrap();
        assert!(meta.is_file() && !meta.is_symlink());
        assert_eq!(fs::read(dst_dir.join("link.txt")).unwrap(), b"payload");
    }

    fn status_text(app: &App) -> &str {
        app.status_message
            .as_ref()
            .map(|(s, _)| s.as_str())
            .unwrap_or("")
    }

    #[test]
    fn rename_does_not_overwrite_existing_destination() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("old.txt"), b"old data").unwrap();
        fs::write(tmp.path().join("existing.txt"), b"existing data").unwrap();
        let mut app = test_app(tmp.path());

        app.perform_rename("old.txt", "existing.txt");
        assert_eq!(
            fs::read(tmp.path().join("existing.txt")).unwrap(),
            b"existing data"
        );
        assert_eq!(fs::read(tmp.path().join("old.txt")).unwrap(), b"old data");
    }

    #[test]
    fn rename_rejects_dot_and_dotdot_names() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("old.txt"), b"old data").unwrap();
        let mut app = test_app(tmp.path());

        app.perform_rename("old.txt", "..");
        assert_eq!(status_text(&app), "Invalid name");
        app.perform_rename("old.txt", ".");
        assert_eq!(status_text(&app), "Invalid name");
        assert!(tmp.path().join("old.txt").exists());
    }

    #[test]
    fn batch_rename_assigns_numbers_in_display_order() {
        let root = TempDir::new().unwrap();
        for round in 0..10 {
            let dir = root.path().join(format!("round{}", round));
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("a.txt"), b"A").unwrap();
            fs::write(dir.join("b.txt"), b"B").unwrap();
            fs::write(dir.join("c.txt"), b"C").unwrap();

            let mut app = test_app(&dir);
            for idx in [2usize, 0, 1] {
                app.selected_indices.insert(idx);
            }
            app.perform_batch_rename("item_{}.txt");
            assert_eq!(fs::read(dir.join("item_1.txt")).unwrap(), b"A");
            assert_eq!(fs::read(dir.join("item_2.txt")).unwrap(), b"B");
            assert_eq!(fs::read(dir.join("item_3.txt")).unwrap(), b"C");
        }
    }

    #[test]
    fn mkdir_and_touch_reject_extra_args_and_dot_names() {
        let tmp = TempDir::new().unwrap();
        let mut app = test_app(tmp.path());

        app.execute_command("mkdir one two");
        assert!(!tmp.path().join("one").exists());
        assert!(!tmp.path().join("one two").exists());
        assert!(status_text(&app).starts_with("Usage:"));

        app.execute_command("touch first.txt extra");
        assert!(!tmp.path().join("first.txt").exists());
        assert!(status_text(&app).starts_with("Usage:"));

        app.execute_command("mkdir ..");
        assert!(!status_text(&app).starts_with("Created directory"));
        app.execute_command("mkdir .");
        assert!(!status_text(&app).starts_with("Created directory"));
        app.execute_command("touch ..");
        assert!(!status_text(&app).starts_with("Created file"));

        app.execute_command("mkdir good");
        assert!(tmp.path().join("good").is_dir());
        app.execute_command("touch good.txt");
        assert!(tmp.path().join("good.txt").is_file());
    }

    #[test]
    fn archive_commands_reject_path_escapes_and_invalid_names() {
        let root = TempDir::new().unwrap();
        let inner = root.path().join("inner");
        fs::create_dir(&inner).unwrap();
        fs::write(inner.join("doc.txt"), b"hello").unwrap();
        let mut app = test_app(&inner);

        let abs_target = root.path().join("abs_archive");
        for cmd in [
            "zip ../escape".to_string(),
            "zip .".to_string(),
            "zip ..".to_string(),
            "zip one two".to_string(),
            format!("zip {}", abs_target.display()),
            "tar ../escape_tar".to_string(),
            "tar .".to_string(),
        ] {
            app.execute_command(&cmd);
            assert!(
                !status_text(&app).starts_with("Created archive"),
                "command {:?} unexpectedly succeeded: {}",
                cmd,
                status_text(&app)
            );
        }

        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        assert_eq!(fs::read_dir(&inner).unwrap().count(), 1);

        app.execute_command("zip myarchive");
        assert!(inner.join("myarchive.zip").is_file());
        app.execute_command("tar myarchive");
        assert!(inner.join("myarchive.tar.gz").is_file());
    }

    #[test]
    fn extract_rejects_dotdot_archive_stem() {
        let root = TempDir::new().unwrap();
        let inner = root.path().join("inner");
        let payload_dir = root.path().join("payload");
        fs::create_dir(&inner).unwrap();
        fs::create_dir(&payload_dir).unwrap();
        let payload_file = payload_dir.join("secret_marker.txt");
        fs::write(&payload_file, b"secret").unwrap();
        let archive = inner.join("...zip");
        files::create_zip_archive(&[payload_file], &archive).unwrap();

        let mut app = test_app(&inner);
        app.selected = app
            .files
            .iter()
            .position(|(n, _)| n == "...zip")
            .expect("archive listed");
        app.execute_command("extract");
        assert!(
            !root.path().join("secret_marker.txt").exists(),
            "archive stem '..' must not extract into the parent directory"
        );
    }

    #[cfg(unix)]
    #[test]
    fn shell_command_preserves_internal_whitespace() {
        let tmp = TempDir::new().unwrap();
        let mut app = test_app(tmp.path());
        app.execute_command(r#"shell printf '%s' 'a   b'"#);
        match &app.mode {
            Mode::ShellOutput(out) => assert!(out.contains("a   b"), "got: {:?}", out),
            other => panic!("expected shell output, got {:?}", other),
        }
    }

    #[test]
    fn batchrename_command_keeps_spaces_in_pattern() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("a.txt"), b"A").unwrap();
        let mut app = test_app(tmp.path());
        app.execute_command("batchrename my photo {}.txt");
        assert_eq!(fs::read(tmp.path().join("my photo 1.txt")).unwrap(), b"A");
    }

    #[test]
    fn filter_dot_argument_clears_filter_instead_of_empty_extension() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("a.txt"), b"A").unwrap();
        let mut app = test_app(tmp.path());

        app.execute_command("filter txt");
        assert_eq!(app.filter_ext.as_deref(), Some("txt"));
        app.execute_command("filter .");
        assert_eq!(app.filter_ext, None);
        assert_eq!(names(&app.files), vec!["a.txt"]);
    }

    fn buffer_text(buffer: &ratatui::buffer::Buffer) -> String {
        let area = *buffer.area();
        let mut out = String::new();
        for y in area.top()..area.bottom() {
            for x in area.left()..area.right() {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn file_list_scrolls_to_keep_selection_visible() {
        use ratatui::backend::TestBackend;

        let tmp = TempDir::new().unwrap();
        for i in 0..60 {
            fs::write(tmp.path().join(format!("file_{:02}.txt", i)), b"").unwrap();
        }
        let mut app = test_app(tmp.path());
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();

        app.handle_key(KeyCode::Char('G'), KeyModifiers::NONE);
        terminal.draw(|f| app.draw(f)).unwrap();
        let text = buffer_text(terminal.backend().buffer());
        assert!(
            text.contains("file_59.txt"),
            "last file must be visible: {}",
            text
        );
        assert!(!text.contains("file_00.txt"), "top file should scroll away");
    }

    #[test]
    fn fuzzy_finder_list_scrolls_to_selected_match() {
        use ratatui::backend::TestBackend;

        let tmp = TempDir::new().unwrap();
        for i in 0..50 {
            fs::write(tmp.path().join(format!("fuzzy_{:02}.txt", i)), b"").unwrap();
        }
        let mut app = test_app(tmp.path());
        app.open_fuzzy_finder();
        app.mode = Mode::FuzzyFinder("fuzzy_".to_string());
        app.update_fuzzy_finder();
        assert_eq!(app.fuzzy_finder_matches.len(), 50);
        for _ in 0..60 {
            app.handle_key(KeyCode::Down, KeyModifiers::NONE);
        }
        assert_eq!(
            app.fuzzy_finder_selected,
            app.fuzzy_finder_matches.len() - 1
        );
        let selected_name = app.fuzzy_finder_paths
            [app.fuzzy_finder_matches[app.fuzzy_finder_selected]]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let first_name = app.fuzzy_finder_paths[app.fuzzy_finder_matches[0]]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        app.files.clear();

        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let text = buffer_text(terminal.backend().buffer());
        assert!(
            text.contains(&selected_name),
            "selected match {} must be visible: {}",
            selected_name,
            text
        );
        assert!(
            !text.contains(&first_name),
            "first match {} should scroll away: {}",
            first_name,
            text
        );
    }

    #[test]
    fn bookmarks_list_scrolls_to_selection() {
        use ratatui::backend::TestBackend;

        let tmp = TempDir::new().unwrap();
        let mut app = test_app(tmp.path());
        app.config.bookmarks = (0..40)
            .map(|i| format!("/bookmark/entry_{:02}", i))
            .collect();
        app.handle_key(KeyCode::Char('B'), KeyModifiers::NONE);
        for _ in 0..30 {
            app.handle_key(KeyCode::Down, KeyModifiers::NONE);
        }

        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let text = buffer_text(terminal.backend().buffer());
        assert!(
            text.contains("entry_30"),
            "selected bookmark must be visible: {}",
            text
        );
        assert!(
            !text.contains("entry_00"),
            "top bookmark should scroll away"
        );
    }

    #[test]
    fn file_viewer_scroll_stays_bounded_and_bottom_shows_page() {
        use ratatui::backend::TestBackend;

        let tmp = TempDir::new().unwrap();
        let mut app = test_app(tmp.path());
        app.file_viewer_content = (0..50)
            .map(|i| (format!("line_{:02}", i), Style::default()))
            .collect();
        app.file_viewer_title = "test.txt".to_string();
        app.mode = Mode::FileViewer;
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();

        app.handle_key(KeyCode::Char('G'), KeyModifiers::NONE);
        terminal.draw(|f| app.draw(f)).unwrap();
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("line_49"), "last line visible: {}", text);
        assert!(
            text.contains("line_48"),
            "bottom view should include context above last line: {}",
            text
        );

        for _ in 0..100 {
            app.handle_key(KeyCode::Char('j'), KeyModifiers::NONE);
        }
        terminal.draw(|f| app.draw(f)).unwrap();
        let text = buffer_text(terminal.backend().buffer());
        assert!(
            text.contains("line_49"),
            "scrolling past bottom must not blank viewer: {}",
            text
        );
    }

    #[test]
    fn file_viewer_ctrl_d_scrolls_half_viewer_page() {
        use ratatui::backend::TestBackend;

        let tmp = TempDir::new().unwrap();
        let mut app = test_app(tmp.path());
        app.file_viewer_content = (0..200)
            .map(|i| (format!("line_{:03}", i), Style::default()))
            .collect();
        app.file_viewer_title = "test.txt".to_string();
        app.mode = Mode::FileViewer;
        let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();

        let viewer_area = centered_rect(90, 85, Rect::new(0, 0, 80, 40));
        let expected_half = (viewer_area.height.saturating_sub(2) as usize / 2).max(1);
        app.handle_key(KeyCode::Char('d'), KeyModifiers::CONTROL);
        assert_eq!(app.file_viewer_scroll, expected_half);
        app.handle_key(KeyCode::Char('u'), KeyModifiers::CONTROL);
        assert_eq!(app.file_viewer_scroll, 0);
    }

    #[test]
    fn shell_output_scroll_clamps_to_last_page() {
        use ratatui::backend::TestBackend;

        let tmp = TempDir::new().unwrap();
        let mut app = test_app(tmp.path());
        let output = (0..50)
            .map(|i| format!("out_line_{:02}", i))
            .collect::<Vec<_>>()
            .join("\n");
        app.mode = Mode::ShellOutput(output);
        for _ in 0..200 {
            app.handle_key(KeyCode::Char('j'), KeyModifiers::NONE);
        }

        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let text = buffer_text(terminal.backend().buffer());
        assert!(
            text.contains("out_line_49"),
            "last shell line must stay visible: {}",
            text
        );
    }

    #[test]
    fn fuzzy_finder_jump_selects_target_hidden_by_filter_or_hidden_flag() {
        let root = TempDir::new().unwrap();
        let sub_a = root.path().join("sub_a");
        let sub_b = root.path().join("sub_b");
        fs::create_dir(&sub_a).unwrap();
        fs::create_dir(&sub_b).unwrap();
        fs::write(sub_a.join("other.rs"), b"").unwrap();
        fs::write(sub_a.join("notes.txt"), b"").unwrap();
        fs::write(sub_b.join("aaa.txt"), b"").unwrap();
        fs::write(sub_b.join(".secret"), b"").unwrap();

        let mut app = test_app(root.path());
        app.filter_ext = Some("rs".to_string());
        app.refresh();
        app.open_fuzzy_finder();
        let rel_a = Path::new("sub_a").join("notes.txt");
        let match_pos = app
            .fuzzy_finder_matches
            .iter()
            .position(|&idx| app.fuzzy_finder_paths[idx].ends_with(&rel_a))
            .expect("notes.txt in fuzzy matches");
        app.fuzzy_finder_selected = match_pos;
        app.handle_key(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            fs::canonicalize(&app.current_dir).unwrap(),
            fs::canonicalize(&sub_a).unwrap()
        );
        assert_eq!(app.selected_name().map(|s| s.as_str()), Some("notes.txt"));

        app.current_dir = root.path().to_path_buf();
        app.show_hidden = false;
        app.filter_ext = None;
        app.refresh();
        app.open_fuzzy_finder();
        let rel_b = Path::new("sub_b").join(".secret");
        let match_pos = app
            .fuzzy_finder_matches
            .iter()
            .position(|&idx| app.fuzzy_finder_paths[idx].ends_with(&rel_b))
            .expect(".secret in fuzzy matches");
        app.fuzzy_finder_selected = match_pos;
        app.handle_key(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            fs::canonicalize(&app.current_dir).unwrap(),
            fs::canonicalize(&sub_b).unwrap()
        );
        assert_eq!(app.selected_name().map(|s| s.as_str()), Some(".secret"));
    }

    #[test]
    fn fuzzy_finder_jump_on_deleted_path_stays_put() {
        let root = TempDir::new().unwrap();
        let sub = root.path().join("sub");
        fs::create_dir(&sub).unwrap();
        let target = sub.join("gone.txt");
        fs::write(&target, b"").unwrap();
        fs::write(sub.join("other.txt"), b"").unwrap();

        let mut app = test_app(root.path());
        app.open_fuzzy_finder();
        let idx = app
            .fuzzy_finder_paths
            .iter()
            .position(|p| p == &target)
            .expect("target in fuzzy paths");
        app.fuzzy_finder_matches = vec![idx];
        app.fuzzy_finder_selected = 0;
        fs::remove_file(&target).unwrap();

        app.handle_key(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.current_dir, root.path());
        assert!(
            !status_text(&app).is_empty(),
            "missing target should set status"
        );
    }

    #[test]
    fn text_inputs_ignore_ctrl_and_alt_characters() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("a.txt"), b"").unwrap();
        let mut app = test_app(tmp.path());

        app.handle_key(KeyCode::Char('/'), KeyModifiers::NONE);
        assert!(matches!(app.mode, Mode::Search));
        app.handle_key(KeyCode::Char('c'), KeyModifiers::CONTROL);
        app.handle_key(KeyCode::Char('x'), KeyModifiers::ALT);
        assert_eq!(app.search_query, "");
        app.handle_key(KeyCode::Char('A'), KeyModifiers::SHIFT);
        assert_eq!(app.search_query, "A");

        app.handle_key(KeyCode::Esc, KeyModifiers::NONE);
        app.handle_key(KeyCode::Char('r'), KeyModifiers::NONE);
        assert!(matches!(app.mode, Mode::Rename(_)));
        app.rename_input.clear();
        app.handle_key(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(app.rename_input, "");
        app.handle_key(KeyCode::Esc, KeyModifiers::NONE);

        app.handle_key(KeyCode::Char(':'), KeyModifiers::NONE);
        app.handle_key(KeyCode::Char('c'), KeyModifiers::CONTROL);
        if let Mode::Command(input) = &app.mode {
            assert!(input.is_empty());
        } else {
            panic!("expected Command mode");
        }
    }

    #[test]
    fn normal_mode_modifier_guards_top_binding_and_rename_key_return() {
        let tmp = TempDir::new().unwrap();
        for i in 0..20 {
            fs::write(tmp.path().join(format!("f_{:02}.txt", i)), b"").unwrap();
        }
        let mut app = test_app(tmp.path());
        app.list_height = 10;

        app.handle_key(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(app.clipboard.is_empty(), "Ctrl+C must not trigger copy");

        app.handle_key(KeyCode::Char('d'), KeyModifiers::CONTROL);
        assert_eq!(app.selected, 5, "Ctrl+D half-page scroll must still work");

        app.config.keys.top = Some("t".to_string());
        app.handle_key(KeyCode::Char('t'), KeyModifiers::NONE);
        assert_eq!(app.selected, 0, "configured top key must go to top");

        app.config.keys.rename = Some("R".to_string());
        app.handle_key(KeyCode::Char('R'), KeyModifiers::SHIFT);
        assert!(
            matches!(app.mode, Mode::Rename(_)),
            "configured rename key 'R' must not fall through to BatchRename"
        );
    }

    #[test]
    fn preview_shows_text_prefix_without_reading_whole_file_as_utf8() {
        use ratatui::backend::TestBackend;

        let tmp = TempDir::new().unwrap();
        let mut bytes = vec![b'a'; 3000];
        bytes.push(0xff);
        bytes.extend(std::iter::repeat_n(b'b', 10_000));
        fs::write(tmp.path().join("big.txt"), bytes).unwrap();
        let mut app = test_app(tmp.path());
        app.selected = app
            .files
            .iter()
            .position(|(n, _)| n == "big.txt")
            .expect("big.txt listed");

        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let text = buffer_text(terminal.backend().buffer());
        assert!(
            !text.contains("Binary file"),
            "text file should preview even with non-UTF8 bytes after the preview window"
        );
        assert!(
            text.contains(&"a".repeat(40)),
            "expected text prefix in preview"
        );
    }

    #[test]
    fn file_viewer_caps_large_text_files() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("huge.txt");
        let mut content = String::from("START_OF_FILE\n");
        let pad_line = format!("{}\n", "p".repeat(511));
        while content.len() < 2 * 1024 * 1024 {
            content.push_str(&pad_line);
        }
        content.push_str("END_OF_FILE_SENTINEL\n");
        fs::write(&path, content).unwrap();

        let mut app = test_app(tmp.path());
        app.open_file_viewer();
        assert!(matches!(app.mode, Mode::FileViewer));
        assert!(app.file_viewer_content[0].0.contains("START_OF_FILE"));
        assert!(
            !app.file_viewer_content
                .iter()
                .any(|(line, _)| line.contains("END_OF_FILE_SENTINEL")),
            "viewer must stop reading after the size cap"
        );
    }

    #[test]
    fn file_viewer_strips_crlf_carriage_returns() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("crlf.txt"),
            b"first line\r\nsecond line\r\nthird",
        )
        .unwrap();
        let mut app = test_app(tmp.path());
        app.open_file_viewer();
        let lines: Vec<&str> = app
            .file_viewer_content
            .iter()
            .map(|(s, _)| s.as_str())
            .collect();
        assert_eq!(lines, vec!["first line", "second line", "third"]);
    }

    #[test]
    fn config_watcher_event_filter_ignores_unrelated_files() {
        use notify::EventKind;
        use notify::event::{CreateKind, DataChange, ModifyKind};

        let dir = Path::new("cfgdir");
        let cfg = dir.join("config.toml");
        let other = dir.join("other.toml");

        let modify_cfg = NotifyEvent::new(EventKind::Modify(ModifyKind::Data(DataChange::Content)))
            .add_path(cfg.clone());
        let modify_other =
            NotifyEvent::new(EventKind::Modify(ModifyKind::Data(DataChange::Content)))
                .add_path(other);
        let create_cfg =
            NotifyEvent::new(EventKind::Create(CreateKind::File)).add_path(cfg.clone());

        assert!(is_config_file_event(&modify_cfg, &cfg));
        assert!(!is_config_file_event(&modify_other, &cfg));
        assert!(!is_config_file_event(&create_cfg, &cfg));
    }

    #[test]
    fn watch_config_dir_returns_none_for_missing_directory() {
        let tmp = TempDir::new().unwrap();
        let missing = tmp.path().join("missing_dir");
        let cfg = missing.join("config.toml");
        assert!(watch_config_dir(&missing, cfg).is_none());
    }

    #[test]
    fn list_files_sorts_by_name() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("charlie.txt"), b"").unwrap();
        fs::write(tmp.path().join("alpha.txt"), b"").unwrap();
        fs::write(tmp.path().join("bravo.txt"), b"").unwrap();
        let listing = App::list_files(tmp.path(), true, SortBy::Name, None);
        assert_eq!(
            names(&listing),
            vec!["alpha.txt", "bravo.txt", "charlie.txt"]
        );
    }

    #[test]
    fn list_files_puts_directories_first() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("aaa_file.txt"), b"").unwrap();
        fs::create_dir(tmp.path().join("zzz_dir")).unwrap();
        fs::create_dir(tmp.path().join("mmm_dir")).unwrap();
        fs::write(tmp.path().join("bbb_file.txt"), b"").unwrap();
        let listing = App::list_files(tmp.path(), true, SortBy::Name, None);
        assert_eq!(
            names(&listing),
            vec!["mmm_dir", "zzz_dir", "aaa_file.txt", "bbb_file.txt"],
            "directories must come first, sorted among themselves"
        );
        assert!(listing[0].1 && listing[1].1, "first two entries are dirs");
        assert!(!listing[2].1 && !listing[3].1, "last two entries are files");
    }

    #[test]
    fn list_files_directories_first_even_when_sorting_by_size() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir(tmp.path().join("dir")).unwrap();
        fs::write(tmp.path().join("small.txt"), b"x").unwrap();
        let listing = App::list_files(tmp.path(), true, SortBy::Size, None);
        assert_eq!(names(&listing), vec!["dir", "small.txt"]);
    }

    #[test]
    fn list_files_sorts_by_size_ascending() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("big.txt"), vec![0u8; 300]).unwrap();
        fs::write(tmp.path().join("small.txt"), vec![0u8; 10]).unwrap();
        fs::write(tmp.path().join("mid.txt"), vec![0u8; 100]).unwrap();
        let listing = App::list_files(tmp.path(), true, SortBy::Size, None);
        assert_eq!(names(&listing), vec!["small.txt", "mid.txt", "big.txt"]);
    }

    #[test]
    fn list_files_sorts_by_modified_ascending() {
        let tmp = TempDir::new().unwrap();
        let oldest = tmp.path().join("oldest.txt");
        let middle = tmp.path().join("middle.txt");
        let newest = tmp.path().join("newest.txt");
        fs::write(&oldest, b"").unwrap();
        fs::write(&middle, b"").unwrap();
        fs::write(&newest, b"").unwrap();
        let now = SystemTime::now();
        fs::File::options()
            .write(true)
            .open(&oldest)
            .unwrap()
            .set_modified(now - Duration::from_secs(300))
            .unwrap();
        fs::File::options()
            .write(true)
            .open(&middle)
            .unwrap()
            .set_modified(now - Duration::from_secs(200))
            .unwrap();
        fs::File::options()
            .write(true)
            .open(&newest)
            .unwrap()
            .set_modified(now - Duration::from_secs(100))
            .unwrap();
        let listing = App::list_files(tmp.path(), true, SortBy::Modified, None);
        assert_eq!(
            names(&listing),
            vec!["oldest.txt", "middle.txt", "newest.txt"]
        );
    }

    #[test]
    fn list_files_hides_dotfiles_when_show_hidden_off() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("visible.txt"), b"").unwrap();
        fs::write(tmp.path().join(".hidden"), b"").unwrap();
        fs::create_dir(tmp.path().join(".hiddendir")).unwrap();
        let shown = App::list_files(tmp.path(), false, SortBy::Name, None);
        assert_eq!(names(&shown), vec!["visible.txt"]);
        let all = App::list_files(tmp.path(), true, SortBy::Name, None);
        assert_eq!(all.len(), 3);
    }

    #[test]
    fn list_files_extension_filter_matches_files_only() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("song.rs"), b"").unwrap();
        fs::write(tmp.path().join("notes.txt"), b"").unwrap();
        fs::write(tmp.path().join("UPPER.RS"), b"").unwrap();
        fs::create_dir(tmp.path().join("src")).unwrap();
        let listing = App::list_files(tmp.path(), true, SortBy::Name, Some("rs"));
        assert_eq!(
            names(&listing),
            vec!["src", "UPPER.RS", "song.rs"],
            "dirs pass through filter; extension match is case-insensitive"
        );
    }

    #[test]
    fn list_files_empty_directory_returns_empty() {
        let tmp = TempDir::new().unwrap();
        let listing = App::list_files(tmp.path(), true, SortBy::Name, None);
        assert!(listing.is_empty());
    }

    #[test]
    fn list_files_missing_directory_returns_empty() {
        let listing = App::list_files(
            Path::new("/definitely/not/a/real/dir"),
            true,
            SortBy::Name,
            None,
        );
        assert!(listing.is_empty());
    }
}
