use std::{
    cell::{Cell, RefCell},
    io::{Read, Seek, SeekFrom},
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, SystemTime},
};

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme, Disableable as _, IndexPath, Selectable as _, Sizable, WindowExt as _,
    button::{Button, ButtonVariant, ButtonVariants as _},
    clipboard::Clipboard,
    h_flex,
    input::{
        Editor, EditorState, FoldRange, HighlightStyleResolver, InputEdit, InputHighlighter,
        InputHighlighterFactory, Rope, RopeExt as _, Search,
    },
    searchable_list::{SearchableGroup, SearchableVec},
    select::{Select, SelectEvent, SelectItem, SelectState},
    v_flex,
};
use gpui_kit::{
    App, AppContext, ClickEvent, Context, Entity, HighlightStyle, Hsla, IntoElement, ParentElement,
    Render, SharedString, StyleRefinement, Styled, Subscription, Task, WeakEntity, Window, div,
    prelude::*, relative, rems,
};
use launcher_bridge::{BackendSender, LogViewOptions, MessageToBackend};
use launcher_i18n as t;

use crate::entity::settings::LauncherSettingsEntries;

const MAX_LINES: usize = 50_000;
const MAX_TAIL_BYTES: u64 = 16 * 1024 * 1024;
const LOG_LANGUAGE: &str = "potato-log";
const LIST_REFRESH_TICKS: u32 = 10;
const SCROLL_TO_END: f64 = -1e9;

#[derive(Clone, Copy, PartialEq)]
enum Level {
    Plain,
    Debug,
    Warn,
    Error,
}

#[derive(Clone, Copy)]
struct LineKind {
    level: Level,
    trace: bool,
}

fn tagged_level(line: &str) -> Option<Level> {
    [
        ("/FATAL]", Level::Error),
        ("/ERROR]", Level::Error),
        ("/WARN]", Level::Warn),
        ("/DEBUG]", Level::Debug),
        ("/TRACE]", Level::Debug),
        ("/INFO]", Level::Plain),
    ]
    .into_iter()
    .find(|(tag, _)| line.contains(tag))
    .map(|(_, level)| level)
}

fn is_exception_header(line: &str) -> bool {
    let name = line.split([':', ' ']).next().unwrap_or_default();
    name.contains('.')
        && (name.ends_with("Exception") || name.ends_with("Error") || name.ends_with("Throwable"))
}

fn classify(line: &str, prev: Option<LineKind>) -> LineKind {
    let trimmed = line.trim_start();
    let indented = trimmed.len() != line.len();
    let trace = (indented && (trimmed.starts_with("at ") || trimmed.starts_with("... ")))
        || trimmed.starts_with("Caused by:")
        || trimmed.starts_with("Suppressed:");
    let inherited = prev.map_or(Level::Plain, |prev| prev.level);
    let level = if let Some(level) = tagged_level(line) {
        level
    } else if trace || (indented && !trimmed.is_empty()) {
        inherited
    } else if is_exception_header(line) || line.starts_with("Exception in thread") {
        Level::Error
    } else if line.starts_with("WARNING") {
        Level::Warn
    } else {
        Level::Plain
    };
    LineKind { level, trace }
}

fn classify_lines<'a>(
    lines: impl Iterator<Item = &'a str>,
    mut prev: Option<LineKind>,
) -> Vec<LineKind> {
    lines
        .map(|line| {
            let kind = classify(line, prev);
            prev = Some(kind);
            kind
        })
        .collect()
}

fn line_starts(text: &str, base: usize, first_row: bool) -> Vec<usize> {
    first_row
        .then_some(base)
        .into_iter()
        .chain(text.match_indices('\n').map(|(index, _)| base + index + 1))
        .collect()
}

fn fold_ranges(kinds: &[LineKind], from_row: usize) -> Vec<FoldRange> {
    let mut folds = Vec::new();
    let mut row = from_row.max(1);
    while row < kinds.len() {
        if kinds[row].trace && !kinds[row - 1].trace {
            let start = row - 1;
            let mut end = row;
            while end + 1 < kinds.len() && kinds[end + 1].trace {
                end += 1;
            }
            if end - start >= 2 {
                let next_starts_trace = kinds.get(end + 2).is_some_and(|kind| kind.trace);
                let last = if end + 1 < kinds.len() && !next_starts_trace {
                    end + 1
                } else {
                    end
                };
                folds.push(FoldRange::new(start, last));
            }
            row = end + 1;
        } else {
            row += 1;
        }
    }
    folds
}

#[derive(Clone, Copy)]
struct LevelColors {
    debug: Hsla,
    warn: Hsla,
    error: Hsla,
}

struct LogHighlighter {
    starts: Rc<RefCell<Vec<usize>>>,
    kinds: Rc<RefCell<Vec<LineKind>>>,
    folds: Rc<RefCell<Vec<FoldRange>>>,
    colored: Rc<Cell<bool>>,
    colors: LevelColors,
}

impl LogHighlighter {
    fn style(&self, row: usize) -> HighlightStyle {
        if !self.colored.get() {
            return HighlightStyle::default();
        }
        let color = match self.kinds.borrow().get(row).map(|kind| kind.level) {
            Some(Level::Debug) => self.colors.debug,
            Some(Level::Warn) => self.colors.warn,
            Some(Level::Error) => self.colors.error,
            _ => return HighlightStyle::default(),
        };
        HighlightStyle {
            color: Some(color),
            ..Default::default()
        }
    }
}

impl InputHighlighter for LogHighlighter {
    fn language(&self) -> SharedString {
        LOG_LANGUAGE.into()
    }

    fn update(
        &mut self,
        _edit: Option<InputEdit>,
        _text: &Rope,
        _folding: bool,
        _window: &mut Window,
        _cx: &mut Context<EditorState>,
    ) {
    }

    fn styles(
        &self,
        range: &Range<usize>,
        _resolver: &dyn HighlightStyleResolver,
    ) -> Vec<(Range<usize>, HighlightStyle)> {
        let starts = self.starts.borrow();
        let mut styles: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
        let mut push = |segment: Range<usize>, style: HighlightStyle| match styles.last_mut() {
            Some((last, last_style)) if *last_style == style && last.end == segment.start => {
                last.end = segment.end;
            }
            _ => styles.push((segment, style)),
        };
        let mut pos = range.start;
        let mut row = starts
            .partition_point(|start| *start <= pos)
            .saturating_sub(1);
        while pos < range.end && row < starts.len() {
            let segment_end = starts
                .get(row + 1)
                .map_or(range.end, |next| (*next).min(range.end));
            if segment_end > pos {
                push(pos..segment_end, self.style(row));
                pos = segment_end;
            }
            row += 1;
        }
        if pos < range.end {
            push(pos..range.end, HighlightStyle::default());
        }
        styles
    }

    fn fold_ranges(&self, _text: &Rope) -> Vec<FoldRange> {
        self.folds.borrow().clone()
    }

    fn fold_ranges_for_edit(&self, range: Range<usize>, text: &Rope) -> Vec<FoldRange> {
        let first = text.offset_to_point(range.start.min(text.len())).row;
        let last = text.offset_to_point(range.end.min(text.len())).row;
        self.folds
            .borrow()
            .iter()
            .filter(|fold| fold.start_line >= first && fold.start_line <= last)
            .copied()
            .collect()
    }
}

#[derive(Debug, Clone)]
pub struct LogFile {
    path: PathBuf,
    title: SharedString,
}

impl SelectItem for LogFile {
    type Value = PathBuf;

    fn title(&self) -> SharedString {
        self.title.clone()
    }

    fn value(&self) -> &PathBuf {
        &self.path
    }
}

type FileList = SearchableVec<SearchableGroup<LogFile>>;

fn file_entry(path: PathBuf) -> LogFile {
    let title = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    LogFile {
        path,
        title: title.into(),
    }
}

fn files_in(dir: &Path, keep: impl Fn(&str) -> bool) -> Vec<(PathBuf, SystemTime)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_str().is_some_and(&keep))
        .filter_map(|entry| {
            let meta = entry.metadata().ok().filter(|meta| meta.is_file())?;
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            Some((entry.path(), modified))
        })
        .collect()
}

fn newest_first(mut files: Vec<(PathBuf, SystemTime)>) -> Vec<PathBuf> {
    files.sort_by_key(|(_, modified)| std::cmp::Reverse(*modified));
    files.into_iter().map(|(path, _)| path).collect()
}

fn list_files(live_path: &Path, game_dir: &Path) -> Vec<SearchableGroup<LogFile>> {
    let mut groups = vec![
        SearchableGroup::new(t::logs::group_launcher()).item(LogFile {
            path: live_path.to_path_buf(),
            title: t::logs::current_run().into(),
        }),
    ];

    let mut game = newest_first(files_in(&game_dir.join("logs"), |name| {
        name.ends_with(".log") || name.ends_with(".log.gz")
    }));
    if let Some(latest) = game.iter().position(|path| path.ends_with("latest.log")) {
        let latest = game.remove(latest);
        game.insert(0, latest);
    }
    if !game.is_empty() {
        groups.push(
            SearchableGroup::new(t::logs::group_game()).items(game.into_iter().map(file_entry)),
        );
    }

    let mut crashes = files_in(&game_dir.join("crash-reports"), |name| {
        name.ends_with(".txt")
    });
    crashes.extend(files_in(game_dir, |name| {
        name.starts_with("hs_err_pid") && name.ends_with(".log")
    }));
    let crashes = newest_first(crashes);
    if !crashes.is_empty() {
        groups.push(
            SearchableGroup::new(t::logs::group_crashes())
                .items(crashes.into_iter().map(file_entry)),
        );
    }
    groups
}

fn file_paths(groups: &[SearchableGroup<LogFile>]) -> Vec<PathBuf> {
    groups
        .iter()
        .flat_map(|group| group.items.iter().map(|item| item.path.clone()))
        .collect()
}

fn is_gz(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "gz")
}

struct Loaded {
    text: String,
    partial: Vec<u8>,
    offset: u64,
    kinds: Vec<LineKind>,
    starts: Vec<usize>,
    folds: Vec<FoldRange>,
}

fn tail_start(bytes: &[u8], max: usize) -> usize {
    bytes
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, byte)| **byte == b'\n')
        .nth(max - 1)
        .map_or(0, |(index, _)| index + 1)
}

fn last_lines(text: &str, max: usize) -> &str {
    &text[tail_start(text.as_bytes(), max)..]
}

fn get_skip_to_byte(bytes: &[u8], start: usize) -> usize {
    if bytes[start] == b'\r' {
        return start + 1;
    }
    if bytes.get(start + 1) != Some(&b'[') {
        return start;
    }
    let mut end = start + 2;
    while bytes
        .get(end)
        .is_some_and(|byte| (0x20..=0x3f).contains(byte))
    {
        end += 1;
    }
    if bytes
        .get(end)
        .is_some_and(|byte| (0x40..=0x7e).contains(byte))
    {
        end + 1
    } else {
        start
    }
}

fn decode(mut bytes: Vec<u8>) -> String {
    let mut read_pos = 0;
    let mut write_pos = 0;
    let mut search_pos = 0;
    while let Some(found_delta) = bytes[search_pos..]
        .iter()
        .position(|byte| matches!(byte, 0x1b | b'\r'))
    {
        let curr_pos = search_pos + found_delta;
        let new_pos = get_skip_to_byte(&bytes, curr_pos);
        if new_pos > curr_pos {
            bytes.copy_within(read_pos..curr_pos, write_pos);
            write_pos += curr_pos - read_pos;
            read_pos = new_pos;
        }
        search_pos = new_pos.max(curr_pos + 1);
    }
    let len = bytes.len();
    bytes.copy_within(read_pos..len, write_pos);
    bytes.truncate(write_pos + len - read_pos);
    String::from_utf8(bytes)
        .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned())
}

fn read_log(path: &Path) -> Option<Loaded> {
    let mut bytes = Vec::new();
    let mut file = std::fs::File::open(path).ok()?;
    let (offset, partial) = if is_gz(path) {
        file.read_to_end(&mut bytes).ok()?;
        let offset = bytes.len() as u64;
        let mut decoded = Vec::new();
        flate2::read::GzDecoder::new(bytes.as_slice())
            .read_to_end(&mut decoded)
            .ok()?;
        bytes = decoded;
        (offset, Vec::new())
    } else {
        let start = file.metadata().ok()?.len().saturating_sub(MAX_TAIL_BYTES);
        file.seek(SeekFrom::Start(start)).ok()?;
        file.read_to_end(&mut bytes).ok()?;
        let offset = start + bytes.len() as u64;
        if start > 0
            && let Some(newline) = bytes.iter().position(|byte| *byte == b'\n')
        {
            bytes.drain(..=newline);
        }
        let end = bytes
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |index| index + 1);
        (offset, bytes[end..].to_vec())
    };
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    bytes.drain(..tail_start(&bytes, MAX_LINES));
    let text = decode(bytes);
    let (kinds, starts) = if text.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        (
            classify_lines(text.split('\n'), None),
            line_starts(&text, 0, true),
        )
    };
    let folds = fold_ranges(&kinds, 1);
    Some(Loaded {
        text,
        partial,
        offset,
        kinds,
        starts,
        folds,
    })
}

enum PollResult {
    Reload,
    Read {
        offset: u64,
        partial: Vec<u8>,
        lines: Option<(String, Vec<LineKind>)>,
    },
}

fn poll_file(
    path: &Path,
    offset: u64,
    mut partial: Vec<u8>,
    missing: bool,
    prev: Option<LineKind>,
) -> PollResult {
    let unchanged = |partial: Vec<u8>| PollResult::Read {
        offset,
        partial,
        lines: None,
    };
    let Ok(mut file) = std::fs::File::open(path) else {
        return unchanged(partial);
    };
    let Ok(len) = file.metadata().map(|meta| meta.len()) else {
        return unchanged(partial);
    };
    if len < offset || (missing && len > 0) {
        return PollResult::Reload;
    }
    if len == offset {
        return unchanged(partial);
    }
    let prev_partial_size = partial.len();
    if file.seek(SeekFrom::Start(offset)).is_err() || file.read_to_end(&mut partial).is_err() {
        partial.truncate(prev_partial_size);
        return unchanged(partial);
    }
    let offset = offset + (partial.len() - prev_partial_size) as u64;
    let line_end = partial
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |index| index + 1);
    let new_partial = partial.split_off(line_end);
    let mut full_lines = partial;
    if new_partial.is_empty() {
        full_lines.pop();
    } else {
        full_lines.extend_from_slice(&new_partial);
    }
    let text = decode(full_lines);
    let kinds = classify_lines(text.split('\n'), prev);
    PollResult::Read {
        offset,
        partial: new_partial,
        lines: Some((text, kinds)),
    }
}

pub struct LogView {
    live_path: PathBuf,
    source: PathBuf,
    files: Entity<SelectState<FileList>>,
    toolbar: Entity<LogToolbar>,
    file_paths: Vec<PathBuf>,
    editor: Entity<EditorState>,
    starts: Rc<RefCell<Vec<usize>>>,
    kinds: Rc<RefCell<Vec<LineKind>>>,
    folds: Rc<RefCell<Vec<FoldRange>>>,
    colored: Rc<Cell<bool>>,
    offset: u64,
    /// partially read last line (bytes after last \n)
    partial: Vec<u8>,
    missing: bool,
    loading: bool,
    reading: bool,
    keep_updating: bool,
    wrap: bool,
    collapse: bool,
    sender: BackendSender,
    settings: Entity<LauncherSettingsEntries>,
    _poll: Task<()>,
    _load: Option<Task<()>>,
    _read: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl LogView {
    pub fn new(
        live_path: PathBuf,
        game_dir: PathBuf,
        sender: BackendSender,
        settings: Entity<LauncherSettingsEntries>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let options = settings.read(cx).settings.log_view;
        let starts = Rc::new(RefCell::new(Vec::new()));
        let kinds = Rc::new(RefCell::new(Vec::new()));
        let folds: Rc<RefCell<Vec<FoldRange>>> = Rc::new(RefCell::new(Vec::new()));
        let colored = Rc::new(Cell::new(options.colored));
        let theme = cx.theme();
        let colors = LevelColors {
            debug: theme.muted_foreground,
            warn: theme.warning,
            error: theme.danger,
        };
        let pill_bg = theme.muted;
        let pill_fg = theme.muted_foreground;

        let factory: InputHighlighterFactory = {
            let starts = starts.clone();
            let kinds = kinds.clone();
            let folds = folds.clone();
            let colored = colored.clone();
            Rc::new(move |language| {
                (language == LOG_LANGUAGE).then(|| {
                    Box::new(LogHighlighter {
                        starts: starts.clone(),
                        kinds: kinds.clone(),
                        folds: folds.clone(),
                        colored: colored.clone(),
                        colors,
                    }) as Box<dyn InputHighlighter>
                })
            })
        };
        let placeholder_folds = folds.clone();
        let editor = cx.new(|cx| {
            let mut state = EditorState::new(window, cx)
                .language(LOG_LANGUAGE)
                .line_number(true)
                .soft_wrap(options.wrap)
                .searchable(true)
                .folding(true);
            state.set_scroll_beyond_last_line(Some(0), window, cx);
            state.set_highlighter_factory(factory, cx);
            state.set_fold_placeholder_renderer(
                Some(Rc::new(move |line| {
                    let hidden = placeholder_folds
                        .borrow()
                        .iter()
                        .find(|fold| fold.start_line == line)
                        .map_or(0, |fold| fold.end_line - fold.start_line - 1);
                    div()
                        .ml_2()
                        .px_1p5()
                        .rounded_sm()
                        .bg(pill_bg)
                        .text_color(pill_fg)
                        .child(t::logs::more_lines(hidden))
                        .into_any_element()
                })),
                cx,
            );
            state
        });

        let groups = list_files(&live_path, &game_dir);
        let file_paths = file_paths(&groups);
        let files = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(groups),
                Some(IndexPath::default()),
                window,
                cx,
            )
            .searchable(true)
        });
        let view = cx.entity().downgrade();
        let toolbar = cx.new(|_| LogToolbar { view });
        let subscriptions = vec![
            cx.observe_self(|this, cx| this.toolbar.update(cx, |_, cx| cx.notify())),
            cx.subscribe_in(
                &files,
                window,
                |this, _, event: &SelectEvent<FileList>, window, cx| {
                    let SelectEvent::Confirm(Some(path)) = event else {
                        return;
                    };
                    if *path != this.source {
                        this.source = path.clone();
                        this.load(window, cx);
                    }
                },
            ),
        ];

        let list_paths = (live_path.clone(), game_dir);
        let poll = cx.spawn_in(window, async move |this, cx| {
            let mut tick = 0u32;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(500))
                    .await;
                tick = tick.wrapping_add(1);
                let groups = if tick.is_multiple_of(LIST_REFRESH_TICKS) {
                    let (live_path, game_dir) = list_paths.clone();
                    let task = cx
                        .background_executor()
                        .spawn(async move { list_files(&live_path, &game_dir) });
                    Some(task.await)
                } else {
                    None
                };
                if this
                    .update_in(cx, |this, window, cx| {
                        if let Some(groups) = groups {
                            this.refresh_files(groups, window, cx);
                        }
                        this.poll(window, cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
        });

        let mut view = Self {
            source: live_path.clone(),
            live_path,
            files,
            toolbar,
            file_paths,
            editor,
            starts,
            kinds,
            folds,
            colored,
            offset: 0,
            partial: Vec::new(),
            missing: false,
            loading: false,
            reading: false,
            keep_updating: options.keep_updating,
            wrap: options.wrap,
            collapse: options.collapse,
            sender,
            settings,
            _poll: poll,
            _load: None,
            _read: None,
            _subscriptions: subscriptions,
        };
        view.load(window, cx);
        view
    }

    fn refresh_files(
        &mut self,
        groups: Vec<SearchableGroup<LogFile>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let paths = file_paths(&groups);
        if paths == self.file_paths {
            return;
        }
        self.file_paths = paths;
        let source = self.source.clone();
        self.files.update(cx, |state, cx| {
            state.set_items(SearchableVec::new(groups), window, cx);
            state.set_selected_value(&source, window, cx);
        });
    }

    fn load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = self.source.clone();
        self.loading = true;
        self.cancel_read();
        let task = cx.background_executor().spawn(async move {
            let loaded = read_log(&path);
            (path, loaded)
        });
        self._load = Some(cx.spawn_in(window, async move |this, cx| {
            let (path, loaded) = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if path != this.source {
                    return;
                }
                this.loading = false;
                this.missing = loaded.is_none();
                let loaded = loaded.unwrap_or(Loaded {
                    text: String::new(),
                    partial: Vec::new(),
                    offset: 0,
                    kinds: Vec::new(),
                    starts: Vec::new(),
                    folds: Vec::new(),
                });
                this.offset = loaded.offset;
                this.partial = loaded.partial;
                *this.kinds.borrow_mut() = loaded.kinds;
                *this.starts.borrow_mut() = loaded.starts;
                *this.folds.borrow_mut() = loaded.folds;
                let folds = this.folds.borrow().clone();
                let collapse = this.collapse;
                this.editor.update(cx, |state, cx| {
                    state.set_value(loaded.text, window, cx);
                    state.set_highlighter(LOG_LANGUAGE, cx);
                    state.apply_highlighter_fold_candidates(folds, cx);
                    if collapse {
                        state.fold_all(cx);
                    }
                    state.set_scroll_y_f64(SCROLL_TO_END, cx);
                });
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn update_folds(&self, changed_row: usize) {
        let kinds = self.kinds.borrow();
        let mut folds = self.folds.borrow_mut();
        let keep = folds.partition_point(|fold| fold.end_line + 2 < changed_row);
        folds.truncate(keep);
        let resume = folds.last().map_or(1, |fold| fold.end_line + 1);
        folds.extend(fold_ranges(&kinds, resume));
    }

    fn cancel_read(&mut self) {
        self.reading = false;
        self._read = None;
    }

    fn poll(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.loading || self.reading || !self.keep_updating || is_gz(&self.source) {
            return;
        }
        self.reading = true;
        let path = self.source.clone();
        let offset = self.offset;
        let missing = self.missing;
        let partial = std::mem::take(&mut self.partial);
        let replace_last = !partial.is_empty();
        let prev = {
            let kinds = self.kinds.borrow();
            kinds
                .len()
                .checked_sub(1 + usize::from(replace_last))
                .map(|index| kinds[index])
        };
        let task = cx
            .background_executor()
            .spawn(async move { poll_file(&path, offset, partial, missing, prev) });
        self._read = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.reading = false;
                match result {
                    PollResult::Reload => this.load(window, cx),
                    PollResult::Read {
                        offset,
                        partial,
                        lines,
                    } => {
                        this.offset = offset;
                        this.partial = partial;
                        if let Some((text, kinds)) = lines {
                            this.append(text, kinds, replace_last, window, cx);
                        }
                    }
                }
            });
        }));
    }

    fn append(
        &mut self,
        lines: String,
        added: Vec<LineKind>,
        replace_last: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let replace_start = replace_last
            .then(|| self.starts.borrow().last().copied())
            .flatten();
        let total = self.kinds.borrow().len() + lines.split('\n').count()
            - usize::from(replace_start.is_some());
        if total > MAX_LINES + MAX_LINES / 5 {
            let mut all = self.editor.read(cx).text().to_string();
            match replace_start {
                Some(start) => all.truncate(start),
                None => all.push('\n'),
            }
            all.push_str(&lines);
            let kept = last_lines(&all, MAX_LINES).to_string();
            *self.kinds.borrow_mut() = classify_lines(kept.split('\n'), None);
            *self.starts.borrow_mut() = line_starts(&kept, 0, true);
            *self.folds.borrow_mut() = fold_ranges(&self.kinds.borrow(), 1);
            let folds = self.folds.borrow().clone();
            let collapse = self.collapse;
            self.editor.update(cx, |state, cx| {
                let at_bottom = Self::at_bottom(state);
                let scroll = state.scroll_y_f64();
                state.set_value(kept, window, cx);
                state.apply_highlighter_fold_candidates(folds, cx);
                if collapse {
                    state.fold_all(cx);
                }
                state.set_scroll_y_f64(if at_bottom { SCROLL_TO_END } else { scroll }, cx);
            });
            return;
        }

        // appending may edit the last line and change the folds
        let tail = self.kinds.borrow().len().saturating_sub(1);
        let previous_tail = self
            .folds
            .borrow()
            .last()
            .filter(|fold| fold.end_line >= tail)
            .map(|fold| fold.start_line);
        let tail_was_folded = previous_tail
            .is_some_and(|start| self.editor.read(cx).display_map().is_folded_at(start));
        if replace_start.is_some() {
            self.kinds.borrow_mut().pop();
            self.starts.borrow_mut().pop();
        }
        let changed_row = self.kinds.borrow().len();
        let continues = replace_start.is_none() && changed_row > 0;
        let text = if continues {
            format!("\n{lines}")
        } else {
            lines
        };
        self.kinds.borrow_mut().extend(added);
        let edit_start = replace_start.unwrap_or_else(|| self.editor.read(cx).text().len());
        self.starts
            .borrow_mut()
            .extend(line_starts(&text, edit_start, !continues));
        self.update_folds(changed_row);
        let folds = self.folds.borrow().clone();
        let collapse = self.collapse;
        self.editor.update(cx, |state, cx| {
            let at_bottom = Self::at_bottom(state);
            let scroll = state.scroll_y_f64();
            let selection = state.selected_range();
            let end = state.text().len();
            state.set_selected_range(edit_start..end, cx);
            state.replace(text, window, cx);
            state.set_selected_range(
                selection.start.min(edit_start)..selection.end.min(edit_start),
                cx,
            );
            let tail_folds: Vec<usize> = folds
                .iter()
                .rev()
                .take_while(|fold| fold.end_line >= tail)
                .map(|fold| fold.start_line)
                .collect();
            state.apply_highlighter_fold_candidates(folds, cx);
            state.set_initial_folded_lines(
                tail_folds.into_iter().filter(|start| {
                    if Some(*start) == previous_tail {
                        tail_was_folded
                    } else {
                        collapse
                    }
                }),
                cx,
            );
            state.set_scroll_y_f64(if at_bottom { SCROLL_TO_END } else { scroll }, cx);
        });
        cx.notify();
    }

    fn at_bottom(state: &EditorState) -> bool {
        let viewport = f64::from(f32::from(state.input_bounds().size.height));
        let line = state
            .line_height()
            .map_or(20.0, |height| f64::from(f32::from(height)));
        let max_scroll = (state.content_height_f64() - viewport).max(0.0);
        viewport == 0.0 || -state.scroll_y_f64() >= max_scroll - line * 2.0
    }

    fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_read();
        self.partial.clear();
        self.kinds.borrow_mut().clear();
        self.starts.borrow_mut().clear();
        self.folds.borrow_mut().clear();
        self.editor.update(cx, |state, cx| {
            state.set_value("", window, cx);
            state.apply_highlighter_fold_candidates(Vec::new(), cx);
        });
        cx.notify();
    }

    fn set_collapse(&mut self, collapse: bool, cx: &mut Context<Self>) {
        self.collapse = collapse;
        self.editor.update(cx, |state, cx| {
            if collapse {
                state.fold_all(cx);
            } else {
                state.unfold_all(cx);
            }
        });
        cx.notify();
    }

    fn confirm_upload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let content: std::sync::Arc<str> = self.editor.read(cx).text().to_string().into();
        let sender = self.sender.clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let sender = sender.clone();
            let content = content.clone();
            alert
                .title(t::logs::upload_title())
                .description(t::logs::upload_description())
                .ok_text(t::logs::upload_confirm())
                .ok_variant(ButtonVariant::Primary)
                .show_cancel(true)
                .cancel_text(t::common::cancel())
                .on_ok(move |_, _, _| {
                    sender.send(MessageToBackend::UploadLog(content.clone()));
                    true
                })
        });
    }

    fn save_options(&self, cx: &mut Context<Self>) {
        let mut settings = self.settings.read(cx).settings.clone();
        settings.log_view = LogViewOptions {
            wrap: self.wrap,
            colored: self.colored.get(),
            collapse: self.collapse,
            keep_updating: self.keep_updating,
        };
        self.sender
            .send(MessageToBackend::SetLauncherSettings(settings));
    }

    fn render_toolbar(&self, view: &WeakEntity<Self>, cx: &App) -> impl IntoElement {
        let empty = self.editor.read(cx).text().len() == 0;
        let live_capable = !is_gz(&self.source);
        let separator = || div().w(gpui_kit::px(1.)).h_4().mx_1().bg(cx.theme().border);

        h_flex()
            .gap_1()
            .items_center()
            .child(
                div().w(rems(16.)).child(
                    Select::new(&self.files)
                        .small()
                        .menu_width(rems(22.))
                        .menu_max_h(rems(24.)),
                ),
            )
            .child(div().flex_1())
            .child(
                Self::tool("log-find", IconName::Search, t::logs::find())
                    .disabled(empty)
                    .on_click(listener(view, |this, _, window, cx| {
                        this.editor.update(cx, |state, cx| state.focus(window, cx));
                        window.defer(cx, |window, cx| {
                            window.dispatch_action(Box::new(Search), cx)
                        });
                    })),
            )
            .child(
                Self::tool("log-wrap", IconName::TextWrap, t::logs::wrap())
                    .selected(self.wrap)
                    .on_click(listener(view, |this, _, window, cx| {
                        this.wrap = !this.wrap;
                        let wrap = this.wrap;
                        this.editor
                            .update(cx, |state, cx| state.set_soft_wrap(wrap, window, cx));
                        this.save_options(cx);
                        cx.notify();
                    })),
            )
            .child(
                Self::tool("log-color", IconName::Palette, t::logs::color())
                    .selected(self.colored.get())
                    .on_click(listener(view, |this, _, _, cx| {
                        this.colored.set(!this.colored.get());
                        this.editor
                            .update(cx, |state, cx| state.set_highlighter(LOG_LANGUAGE, cx));
                        this.save_options(cx);
                        cx.notify();
                    })),
            )
            .child(
                Self::tool("log-collapse", IconName::ListCollapse, t::logs::collapse())
                    .selected(self.collapse)
                    .on_click(listener(view, |this, _, _, cx| {
                        this.set_collapse(!this.collapse, cx);
                        this.save_options(cx);
                    })),
            )
            .child(separator())
            .child(
                Self::tool("log-follow", IconName::Radio, t::logs::keep_updating())
                    .selected(self.keep_updating && live_capable)
                    .disabled(!live_capable)
                    .on_click(listener(view, |this, _, window, cx| {
                        this.keep_updating = !this.keep_updating;
                        if this.keep_updating {
                            this.poll(window, cx);
                        }
                        this.save_options(cx);
                        cx.notify();
                    })),
            )
            .child(
                Self::tool("log-bottom", IconName::ArrowDownToLine, t::logs::bottom())
                    .disabled(empty)
                    .on_click(listener(view, |this, _, _, cx| {
                        this.editor
                            .update(cx, |state, cx| state.set_scroll_y_f64(SCROLL_TO_END, cx));
                    })),
            )
            .child(
                Self::tool("log-clear", IconName::Eraser, t::logs::clear())
                    .disabled(empty)
                    .on_click(listener(view, |this, _, window, cx| this.clear(window, cx))),
            )
            .child(separator())
            .child(if empty {
                Self::tool("log-copy", IconName::Copy, t::common::copy())
                    .disabled(true)
                    .into_any_element()
            } else {
                let editor = self.editor.clone();
                Clipboard::new("log-copy")
                    .small()
                    .tooltip(t::common::copy())
                    .value_fn(move |_, cx| editor.read(cx).text().to_string().into())
                    .into_any_element()
            })
            .child(
                Self::tool("log-upload", IconName::Upload, t::logs::upload())
                    .disabled(empty)
                    .on_click(listener(view, |this, _, window, cx| {
                        this.confirm_upload(window, cx)
                    })),
            )
            .child(
                Self::tool("log-open", IconName::ExternalLink, t::logs::open_file())
                    .disabled(self.missing)
                    .on_click(listener(view, |this, _, _, _| {
                        let _ = crate::pages::common::open_path(&this.source);
                    })),
            )
    }

    fn tool(id: &'static str, icon: IconName, tooltip: impl Into<SharedString>) -> Button {
        Button::new(id).small().ghost().icon(icon).tooltip(tooltip)
    }
}

impl Render for LogView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let empty = self.editor.read(cx).text().len() == 0;

        v_flex()
            .size_full()
            .min_h_0()
            .gap_2()
            .child(
                self.toolbar
                    .clone()
                    .cached(StyleRefinement::default().w_full().h_6().flex_none()),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .child(Editor::new(&self.editor).readonly(true).h(relative(1.)))
                    .when(empty && !self.loading, |this| {
                        this.child(
                            div()
                                .absolute()
                                .inset_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child(if self.missing && self.source == self.live_path {
                                    t::logs::empty()
                                } else {
                                    t::logs::empty_file()
                                }),
                        )
                    }),
            )
    }
}

fn listener(
    view: &WeakEntity<LogView>,
    f: impl Fn(&mut LogView, &ClickEvent, &mut Window, &mut Context<LogView>) + 'static,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let view = view.clone();
    move |event, window, cx| {
        let _ = view.update(cx, |this, cx| f(this, event, window, cx));
    }
}

struct LogToolbar {
    view: WeakEntity<LogView>,
}

impl Render for LogToolbar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        match self.view.upgrade() {
            Some(view) => view
                .read(cx)
                .render_toolbar(&self.view, cx)
                .into_any_element(),
            None => div().into_any_element(),
        }
    }
}
