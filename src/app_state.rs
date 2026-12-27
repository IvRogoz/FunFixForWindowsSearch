use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::thread;
use std::time::{Duration, Instant};

use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager};
use tray_icon::menu::{Menu, MenuId, MenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

type TrayInit = (Option<TrayIcon>, Option<MenuId>, Option<MenuId>);

use crate::commands::{
    apply_command_choice, format_latest_window, is_exact_directive_token, matching_commands,
    parse_scope_directive, Command,
};
use crate::indexing;
use crate::platform::{is_process_elevated, open_path, request_self_elevation, reveal_path};
use crate::search::query_has_incomplete_boolean_logic;
use crate::search_worker::{SearchEvent, SearchWorkerMessage};
use crate::storage::{
    load_persisted_scope, load_quick_help_dismissed, persist_quick_help_dismissed, persist_scope,
};
use crate::{
    debug_log, estimate_index_memory_bytes, IndexBackend, IndexEvent, RendererModeRequest,
    SearchItem, SearchScope, WindowModeRequest, DEFAULT_LATEST_WINDOW_SECS, DEFAULT_RESULT_ROWS,
    DELTA_REFRESH_COOLDOWN, KEYBOARD_PAGE_JUMP, MAX_INDEX_EVENTS_PER_TICK, MAX_RESULT_ROWS,
    MAX_SEARCH_EVENTS_PER_TICK, MIN_RESULT_ROWS, QUERY_DEBOUNCE_DELAY, VISIBLE_RESULTS_LIMIT,
};

pub(crate) struct TickOutcome {
    pub(crate) visibility_changed: bool,
    pub(crate) focus_search: bool,
    pub(crate) should_quit: bool,
    pub(crate) window_mode_request: Option<WindowModeRequest>,
    pub(crate) renderer_mode_request: Option<RendererModeRequest>,
}

pub(crate) struct AppState {
    pub(crate) raw_query: String,
    pub(crate) query: String,
    pub(crate) indexed_count: usize,
    // Keep an immediate empty-query preview, never a second full index.
    first_rows: Option<Vec<SearchItem>>,
    corpus_id: u64,
    tracking_id: u64,
    pub(crate) items: Vec<SearchItem>,
    pub(crate) selected: usize,
    pub(crate) last_action: String,
    pub(crate) panel_visible: bool,
    pub(crate) _hotkey_manager: Option<GlobalHotKeyManager>,
    pub(crate) _hotkey: Option<HotKey>,
    pub(crate) _tray_icon: Option<TrayIcon>,
    pub(crate) menu_toggle_id: Option<MenuId>,
    pub(crate) menu_quit_id: Option<MenuId>,
    pub(crate) last_toggle_at: Option<Instant>,
    pub(crate) scope: SearchScope,
    pub(crate) command_selected: usize,
    pub(crate) index_rx: Option<mpsc::Receiver<IndexEvent>>,
    run_index_job: fn(SearchScope, u64, mpsc::Sender<IndexEvent>, Arc<AtomicBool>),
    index_cancel: Option<Arc<AtomicBool>>,
    pub(crate) index_job_counter: u64,
    pub(crate) active_index_job: Option<u64>,
    pub(crate) indexing_in_progress: bool,
    pub(crate) indexing_progress: f32,
    pub(crate) indexing_phase: &'static str,
    pub(crate) index_backend: IndexBackend,
    pub(crate) index_memory_bytes: usize,
    pub(crate) visual_progress_test_active: bool,
    pub(crate) indexing_is_refresh: bool,
    pub(crate) is_elevated: bool,
    pub(crate) show_privilege_overlay: bool,
    pub(crate) show_quick_help_overlay: bool,
    pub(crate) show_about_overlay: bool,
    pub(crate) show_startup_about: bool,
    startup_about_deadline: Option<Instant>,
    pub(crate) quick_help_selected_action: usize,
    pub(crate) pending_query: Option<(String, Instant, u64)>,
    pub(crate) query_edit_counter: u64,
    pub(crate) search_tx: mpsc::Sender<SearchWorkerMessage>,
    pub(crate) search_rx: mpsc::Receiver<SearchEvent>,
    pub(crate) search_generation: u64,
    pub(crate) active_search_job: Option<u64>,
    pub(crate) active_search_cursor: usize,
    pub(crate) needs_search_refresh: bool,
    pub(crate) next_search_refresh_at: Instant,
    pub(crate) latest_only_mode: bool,
    pub(crate) latest_window_secs: i64,
    pub(crate) tracking_enabled: bool,
    pub(crate) result_rows: usize,
    pub(crate) changes_added_since_index: usize,
    pub(crate) changes_updated_since_index: usize,
    pub(crate) changes_deleted_since_index: usize,
    pub(crate) hotkey_retry_after: Option<Instant>,
    pub(crate) skip_scope_persist_once: bool,
    pub(crate) should_exit: bool,
    pub(crate) pending_window_mode_request: Option<WindowModeRequest>,
    pub(crate) pending_renderer_mode_request: Option<RendererModeRequest>,
}

impl AppState {
    pub(crate) fn new(start_visible: bool, startup_scope: Option<SearchScope>) -> Self {
        let (tray_icon, menu_toggle_id, menu_quit_id) = init_tray().unwrap_or((None, None, None));
        let (hotkey_manager, hotkey, hotkey_retry_after) = match init_hotkey() {
            Ok((manager, hotkey)) => (manager, hotkey, None),
            Err(err) => {
                debug_log(&format!("init_hotkey failed: {}", err));
                (
                    None,
                    None,
                    Some(Instant::now() + Duration::from_millis(1200)),
                )
            }
        };
        let persisted_scope = load_persisted_scope();
        let is_elevated = is_process_elevated();
        let arg_scope_override = startup_scope;
        let (search_tx, search_rx) = crate::search_worker::spawn_search_worker();
        let startup_scope = if let Some(scope) = arg_scope_override.clone() {
            scope
        } else if is_elevated {
            persisted_scope
        } else {
            SearchScope::CurrentFolder
        };

        let mut app = Self {
            raw_query: String::new(),
            query: String::new(),
            indexed_count: 0,
            first_rows: Some(Vec::new()),
            corpus_id: 0,
            tracking_id: 0,
            items: Vec::new(),
            selected: 0,
            last_action: "Indexing files...".to_string(),
            panel_visible: start_visible,
            _hotkey_manager: hotkey_manager,
            _hotkey: hotkey,
            _tray_icon: tray_icon,
            menu_toggle_id,
            menu_quit_id,
            last_toggle_at: None,
            scope: startup_scope,
            command_selected: 0,
            index_rx: None,
            run_index_job: indexing::run_index_job,
            index_cancel: None,
            index_job_counter: 0,
            active_index_job: None,
            indexing_in_progress: false,
            indexing_progress: 0.0,
            indexing_phase: "index",
            index_backend: IndexBackend::Detecting,
            index_memory_bytes: 0,
            visual_progress_test_active: false,
            indexing_is_refresh: false,
            is_elevated,
            show_privilege_overlay: !is_elevated,
            show_quick_help_overlay: is_elevated && !load_quick_help_dismissed(),
            show_about_overlay: false,
            show_startup_about: true,
            startup_about_deadline: None,
            quick_help_selected_action: 0,
            pending_query: None,
            query_edit_counter: 0,
            search_tx,
            search_rx,
            search_generation: 0,
            active_search_job: None,
            active_search_cursor: 0,
            needs_search_refresh: false,
            next_search_refresh_at: Instant::now(),
            latest_only_mode: false,
            latest_window_secs: DEFAULT_LATEST_WINDOW_SECS,
            tracking_enabled: true,
            result_rows: DEFAULT_RESULT_ROWS,
            changes_added_since_index: 0,
            changes_updated_since_index: 0,
            changes_deleted_since_index: 0,
            hotkey_retry_after,
            skip_scope_persist_once: !is_elevated && arg_scope_override.is_none(),
            should_exit: false,
            pending_window_mode_request: None,
            pending_renderer_mode_request: None,
        };

        app.begin_index(app.scope.clone());
        app
    }

    pub(crate) fn update_startup_about(&mut self, now: Instant) -> Option<Duration> {
        if !self.show_startup_about || !self.panel_visible {
            return None;
        }
        // Start the two seconds on the first visible frame, after initialization.
        let deadline = *self
            .startup_about_deadline
            .get_or_insert(now + Duration::from_secs(2));
        if now >= deadline {
            self.show_startup_about = false;
            return None;
        }
        Some(deadline.duration_since(now))
    }

    pub(crate) fn about_lines(&self) -> Vec<&'static str> {
        let mut lines = crate::ABOUT_LINES.to_vec();
        if self.show_startup_about {
            *lines.last_mut().unwrap() =
                "Closes after 2 seconds | Indexing continues in the background";
        }
        lines
    }

    pub(crate) fn on_query_changed(&mut self, query: String) {
        if self.show_privilege_overlay {
            self.show_privilege_overlay = false;
        }
        if self.show_quick_help_overlay {
            self.show_quick_help_overlay = false;
        }
        if self.show_about_overlay {
            self.show_about_overlay = false;
        }

        self.raw_query = query;
        self.query_edit_counter = self.query_edit_counter.wrapping_add(1);
        self.cancel_active_search();
        self.items.clear();
        self.selected = 0;
        self.needs_search_refresh = false;
        self.pending_query = Some((
            self.raw_query.clone(),
            Instant::now() + QUERY_DEBOUNCE_DELAY,
            self.query_edit_counter,
        ));

        let count = matching_commands(&self.raw_query, self.tracking_enabled).count();
        self.command_selected = self.command_selected.min(count.saturating_sub(1));
    }

    pub(crate) fn activate_selected(&mut self) {
        self.activate_selected_with(open_path);
    }

    fn activate_selected_with(&mut self, open: impl FnOnce(&str) -> Result<(), String>) {
        if self.show_quick_help_overlay && !self.show_startup_about {
            if self.quick_help_selected_action == 0 {
                self.show_quick_help_overlay = false;
            } else {
                self.show_quick_help_overlay = false;
                persist_quick_help_dismissed(true);
            }
            return;
        }

        let first_token = self.raw_query.split_whitespace().next().unwrap_or("");
        if is_exact_directive_token(first_token, self.tracking_enabled) {
            self.apply_raw_query(self.raw_query.clone(), true);
        } else if first_token.starts_with('/') {
            let choice = matching_commands(&self.raw_query, self.tracking_enabled)
                .nth(self.command_selected);
            if let Some(choice) = choice {
                let new_raw = apply_command_choice(&self.raw_query, choice.command);
                self.apply_raw_query(new_raw, true);
            } else {
                self.last_action = format!("Unknown command: {}", first_token);
            }
        } else if self.results_ready() {
            if let Some(item) = self.items.get(self.selected) {
                self.last_action = path_action_status("Open", &item.path, open(&item.path));
            }
        }
    }

    pub(crate) fn on_escape(&mut self) {
        if self.show_privilege_overlay && !self.show_startup_about {
            self.show_privilege_overlay = false;
            return;
        }
        if self.show_about_overlay && !self.show_startup_about {
            self.show_about_overlay = false;
            return;
        }
        if self.show_quick_help_overlay && !self.show_startup_about {
            self.show_quick_help_overlay = false;
            return;
        }
        self.panel_visible = false;
    }

    fn navigate(&mut self, next: impl FnOnce(usize, usize) -> usize) {
        let suggestions = matching_commands(&self.raw_query, self.tracking_enabled).count();
        let (selected, len) = if suggestions > 0 {
            (&mut self.command_selected, suggestions)
        } else {
            (&mut self.selected, self.items.len())
        };
        if len > 0 {
            *selected = next(*selected, len - 1);
        }
    }

    pub(crate) fn on_move_down(&mut self) {
        if self.show_quick_help_overlay && !self.show_startup_about {
            self.quick_help_selected_action = 1;
        } else {
            self.navigate(|selected, last| selected.saturating_add(1).min(last));
        }
    }

    pub(crate) fn on_move_up(&mut self) {
        if self.show_quick_help_overlay && !self.show_startup_about {
            self.quick_help_selected_action = 0;
        } else {
            self.navigate(|selected, _| selected.saturating_sub(1));
        }
    }

    pub(crate) fn on_page_down(&mut self) {
        self.navigate(|selected, last| selected.saturating_add(KEYBOARD_PAGE_JUMP).min(last));
    }

    pub(crate) fn on_page_up(&mut self) {
        self.navigate(|selected, _| selected.saturating_sub(KEYBOARD_PAGE_JUMP));
    }

    pub(crate) fn on_home(&mut self) {
        self.navigate(|_, _| 0);
    }

    pub(crate) fn on_end(&mut self) {
        self.navigate(|_, last| last);
    }

    pub(crate) fn on_alt_enter(&mut self) {
        self.reveal_selected_with(reveal_path);
    }

    fn reveal_selected_with(&mut self, reveal: impl FnOnce(&str) -> Result<(), String>) {
        if (self.show_quick_help_overlay && !self.show_startup_about) || !self.results_ready() {
            return;
        }
        if let Some(item) = self.items.get(self.selected) {
            self.last_action = path_action_status("Reveal", &item.path, reveal(&item.path));
        }
    }

    fn results_ready(&self) -> bool {
        self.pending_query.is_none()
            && self.active_search_job.is_none()
            && !self.needs_search_refresh
    }

    fn apply_raw_query(&mut self, raw_query: String, execute_directives: bool) {
        self.pending_query = None;
        self.needs_search_refresh = false;
        self.raw_query = raw_query;
        let parsed = parse_scope_directive(&self.raw_query);
        self.query = parsed.clean_query;
        let command = parsed.command.filter(|_| execute_directives);

        if matches!(command, None | Some(Command::Scope(_))) {
            let cmd = self.raw_query.trim_start();
            if !cmd.starts_with("/latest") && !cmd.starts_with("/last") {
                self.latest_only_mode = false;
            }
        }
        if let Some(command) = command {
            self.execute_command(command);
        } else {
            self.schedule_search_from_current_query();
        }
    }

    fn execute_command(&mut self, command: Command) {
        match command {
            Command::Scope(scope) => return self.apply_scope_command(scope),
            Command::TestProgress => {
                self.visual_progress_test_active = true;
                self.indexing_in_progress = true;
                self.indexing_progress = 0.0;
                self.last_action = "Running visual progress test".to_string();
            }
            Command::Exit => self.should_exit = true,
            Command::Elevate => {
                if self.is_elevated {
                    self.last_action = "Already elevated".to_string();
                    return;
                }
                match request_self_elevation(&self.scope) {
                    Ok(()) => self.should_exit = true,
                    Err(err) => self.last_action = err,
                }
            }
            Command::Latest(_) if !self.tracking_enabled => {
                self.last_action = "Tracking is off (use /track to enable)".to_string();
            }
            Command::Latest(window) => {
                self.latest_only_mode = true;
                if let Some(seconds) = window {
                    self.latest_window_secs = seconds;
                }
                self.query.clear();
                self.last_action = format!(
                    "Showing files changed in last {}",
                    format_latest_window(self.latest_window_secs)
                );
                self.schedule_search_from_current_query();
            }
            Command::ToggleTracking => {
                // Clearing history interrupts a scan. Retire its generation before
                // clear_command_input decides whether to request new results.
                self.cancel_active_search();
                self.tracking_enabled = !self.tracking_enabled;
                self.latest_only_mode = false;
                self.tracking_id = self.tracking_id.wrapping_add(1);
                let _ = self.search_tx.send(SearchWorkerMessage::ClearRecentEvents);
                if self.tracking_enabled {
                    self.last_action = "Tracking enabled".to_string();
                } else {
                    self.last_action = "Tracking disabled".to_string();
                    self.changes_added_since_index = 0;
                    self.changes_updated_since_index = 0;
                    self.changes_deleted_since_index = 0;
                }
            }
            Command::ToggleFullscreen => {
                self.pending_window_mode_request = Some(WindowModeRequest::ToggleFullscreen);
                self.last_action = "Toggling fullscreen".to_string();
            }
            Command::ToggleFullHeight => {
                self.pending_window_mode_request = Some(WindowModeRequest::ToggleFullHeight);
                self.last_action = "Toggling full-height mode".to_string();
            }
            Command::Rows(Some(rows)) => {
                self.result_rows = rows.clamp(MIN_RESULT_ROWS, MAX_RESULT_ROWS);
                self.pending_window_mode_request =
                    Some(WindowModeRequest::SetResultRows(self.result_rows));
                self.last_action = format!("Showing {} result rows", self.result_rows);
            }
            Command::Rows(None) => {
                self.last_action =
                    format!("Usage: /rows N ({}-{})", MIN_RESULT_ROWS, MAX_RESULT_ROWS);
            }
            Command::Gpu => {
                self.pending_renderer_mode_request = Some(RendererModeRequest::Gpu);
                self.last_action = "Switching renderer to GPU".to_string();
            }
            Command::Soft => {
                self.pending_renderer_mode_request = Some(RendererModeRequest::Soft);
                self.last_action = "Switching renderer to soft".to_string();
            }
            Command::About => {
                self.show_about_overlay = true;
                self.last_action = "Showing about info".to_string();
            }
            Command::Reindex => {
                self.latest_only_mode = false;
                self.query.clear();
                self.last_action = format!("Reindexing scope: {}", self.scope.label());
                self.begin_index(self.scope.clone());
            }
        }
        if self.raw_query.trim_start().starts_with('/') {
            self.clear_command_input();
        }
    }

    fn apply_scope_command(&mut self, new_scope: SearchScope) {
        if self.raw_query.trim_start().starts_with('/') {
            // Strip the scope directive, leaving the search terms editable.
            self.raw_query.clone_from(&self.query);
            self.command_selected = 0;
        }
        if self.indexing_in_progress && self.scope == new_scope {
            self.last_action = format!("Already indexing scope: {}", self.scope.label());
            if self.indexing_is_refresh {
                self.schedule_search_from_current_query();
            }
            return;
        }

        self.scope = new_scope;
        self.last_action = format!("Indexing scope: {}", self.scope.label());
        self.begin_index(self.scope.clone());
    }

    fn clear_command_input(&mut self) {
        self.raw_query.clear();
        self.query.clear();
        self.pending_query = None;
        self.command_selected = 0;
        if !self.should_exit
            && self.active_search_job.is_none()
            && (!self.indexing_in_progress || self.indexing_is_refresh)
        {
            self.schedule_search_from_current_query();
        }
    }

    fn begin_index(&mut self, scope: SearchScope) {
        let cancel = self.replace_index_cancellation();
        self.index_job_counter += 1;
        let job_id = self.index_job_counter;
        self.active_index_job = Some(job_id);
        self.scope = scope.clone();
        if self.skip_scope_persist_once {
            self.skip_scope_persist_once = false;
        } else {
            persist_scope(&self.scope);
        }
        self.visual_progress_test_active = false;
        self.indexing_in_progress = true;
        self.indexing_progress = 0.0;
        self.indexing_phase = "index";
        self.indexing_is_refresh = false;
        self.index_backend = IndexBackend::Detecting;
        self.index_memory_bytes = 0;
        self.cancel_active_search();
        self.items.clear();
        self.selected = 0;
        let _ = self.search_tx.send(SearchWorkerMessage::Clear);
        self.needs_search_refresh = false;
        self.first_rows = Some(Vec::new());
        self.indexed_count = 0;
        self.corpus_id = self.corpus_id.wrapping_add(1);
        self.changes_added_since_index = 0;
        self.changes_updated_since_index = 0;
        self.changes_deleted_since_index = 0;

        let (tx, rx) = mpsc::channel::<IndexEvent>();
        self.index_rx = Some(rx);

        let run_index_job = self.run_index_job;
        thread::spawn(move || {
            run_index_job(scope, job_id, tx, cancel);
        });
    }

    fn replace_index_cancellation(&mut self) -> Arc<AtomicBool> {
        if let Some(previous) = self.index_cancel.take() {
            previous.store(true, Ordering::Release);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.index_cancel = Some(Arc::clone(&cancel));
        cancel
    }

    pub(crate) fn process_tick(&mut self) -> TickOutcome {
        let mut out = TickOutcome {
            visibility_changed: false,
            focus_search: false,
            should_quit: false,
            window_mode_request: None,
            renderer_mode_request: None,
        };

        out.window_mode_request = self.pending_window_mode_request.take();
        out.renderer_mode_request = self.pending_renderer_mode_request.take();

        if self.visual_progress_test_active {
            self.indexing_in_progress = true;
            self.indexing_progress = (self.indexing_progress + 0.03).min(1.0);

            if self.indexing_progress >= 1.0 {
                self.visual_progress_test_active = false;
                self.indexing_in_progress = false;
                self.last_action = "Visual progress test complete".to_string();
            }
        }

        if self.panel_visible {
            if let Some((pending_query, due_at, edit_id)) = self.pending_query.clone() {
                if Instant::now() >= due_at && edit_id == self.query_edit_counter {
                    self.pending_query = None;
                    self.apply_raw_query(pending_query, false);
                }
            }

            if self.pending_query.is_some() {
                self.cancel_active_search();
            }

            if self.needs_search_refresh
                && self.pending_query.is_none()
                && Instant::now() >= self.next_search_refresh_at
            {
                self.needs_search_refresh = false;
                self.next_search_refresh_at = Instant::now() + DELTA_REFRESH_COOLDOWN;
                self.schedule_search_from_current_query();
            }
        }

        for _ in 0..MAX_SEARCH_EVENTS_PER_TICK {
            let Ok(event) = self.search_rx.try_recv() else {
                break;
            };
            self.handle_search_event(event);
        }

        self.process_index_events(&mut out);

        if self._hotkey_manager.is_none() || self._hotkey.is_none() {
            let should_retry = self
                .hotkey_retry_after
                .is_none_or(|due| Instant::now() >= due);
            if should_retry {
                match init_hotkey() {
                    Ok((manager, hotkey)) => {
                        self._hotkey_manager = manager;
                        self._hotkey = hotkey;
                        self.hotkey_retry_after = None;
                        self.last_action = "Global hotkey ready".to_string();
                    }
                    Err(err) => {
                        debug_log(&format!("hotkey retry failed: {}", err));
                        self.hotkey_retry_after =
                            Some(Instant::now() + Duration::from_millis(1200));
                    }
                }
            }
        }

        let mut toggled = false;
        while let Ok(event) = GlobalHotKeyEvent::receiver().try_recv() {
            if let Some(hotkey) = &self._hotkey {
                if event.id == hotkey.id() {
                    toggled = true;
                }
            }
        }

        while let Ok(event) = tray_icon::menu::MenuEvent::receiver().try_recv() {
            if self
                .menu_toggle_id
                .as_ref()
                .is_some_and(|id| event.id == *id)
            {
                toggled = true;
            }
            if self.menu_quit_id.as_ref().is_some_and(|id| event.id == *id) {
                out.should_quit = true;
            }
        }

        if toggled {
            if let Some(last) = self.last_toggle_at {
                if last.elapsed() < Duration::from_millis(220) {
                    return out;
                }
            }
            self.last_toggle_at = Some(Instant::now());
            self.panel_visible = !self.panel_visible;
            if self.panel_visible {
                if self.needs_search_refresh || self.items.is_empty() {
                    self.schedule_search_from_current_query();
                }
                out.focus_search = true;
            }
            out.visibility_changed = true;
        }

        if self.should_exit {
            out.should_quit = true;
        }

        out
    }

    fn handle_search_event(&mut self, event: SearchEvent) {
        match event {
            SearchEvent::Progress {
                generation,
                scanned,
                total,
            } if self.active_search_job == Some(generation) => {
                self.active_search_cursor = scanned.min(total);
            }
            SearchEvent::Done { generation, items }
                if self.active_search_job == Some(generation) =>
            {
                self.items = items;
                self.active_search_job = None;
                self.active_search_cursor = 0;
                self.clamp_selected();
            }
            SearchEvent::DeltaApplied {
                corpus_id,
                tracking_id,
                total,
                stats,
            } if corpus_id == self.corpus_id => {
                self.indexed_count = total;
                self.index_memory_bytes = self
                    .index_memory_bytes
                    .saturating_add(stats.bytes_added)
                    .saturating_sub(stats.bytes_removed);
                if tracking_id == Some(self.tracking_id) {
                    self.changes_added_since_index += stats.added;
                    self.changes_updated_since_index += stats.updated;
                    self.changes_deleted_since_index += stats.deleted;
                }
                if tracking_id == self.tracking_enabled.then_some(self.tracking_id) {
                    self.last_action = format!(
                        "Live index update: {} items [{}]",
                        total,
                        self.scope.label()
                    );
                }
            }
            // An index replacement or newer query superseded this response.
            _ => {}
        }
    }

    fn process_index_events(&mut self, out: &mut TickOutcome) {
        if let Some(rx) = &self.index_rx {
            let mut pending = Vec::new();
            for _ in 0..MAX_INDEX_EVENTS_PER_TICK {
                match rx.try_recv() {
                    Ok(event) => pending.push(event),
                    Err(_) => break,
                }
            }

            for event in pending {
                match event {
                    IndexEvent::SnapshotLoaded { job_id, items } => {
                        if self.active_index_job == Some(job_id) {
                            self.indexing_is_refresh = true;
                            self.install_corpus(items);
                            self.schedule_search_from_current_query();
                            self.last_action = format!(
                                "Loaded snapshot: {} items [{}]",
                                self.indexed_count,
                                self.scope.label()
                            );
                        }
                    }
                    IndexEvent::Progress {
                        job_id,
                        current,
                        total,
                        phase,
                    } => {
                        if self.active_index_job == Some(job_id) {
                            self.indexing_in_progress = true;
                            self.indexing_phase = phase;
                            self.indexing_progress = if total == 0 {
                                0.0
                            } else {
                                (current as f32 / total as f32).clamp(0.0, 1.0)
                            };
                        }
                    }
                    IndexEvent::Done {
                        job_id,
                        items,
                        backend,
                        unavailable_roots,
                    } => {
                        if self.active_index_job == Some(job_id) {
                            self.indexing_in_progress = false;
                            self.indexing_progress = 1.0;
                            self.indexing_phase = "done";
                            self.index_backend = backend;
                            self.install_corpus(items);
                            if unavailable_roots > 0 {
                                self.last_action = format!(
                                    "Scan incomplete. Unavailable locations: {}. Showing {} items, including cached matches.",
                                    unavailable_roots, self.indexed_count
                                );
                            } else if self.indexed_count == 0 && backend == IndexBackend::Detecting
                            {
                                self.last_action = "NTFS indexing unavailable (run elevated and ensure USN journal is available)".to_string();
                            } else {
                                self.last_action = format!(
                                    "Indexed {} files [{}]",
                                    self.indexed_count,
                                    self.scope.label()
                                );
                            }
                            self.schedule_search_from_current_query();
                            out.focus_search = true;
                        }
                    }
                    IndexEvent::Delta {
                        job_id,
                        upserts,
                        deleted_paths,
                    } => {
                        if self.active_index_job == Some(job_id) {
                            self.apply_index_delta(upserts, deleted_paths);
                            self.indexing_in_progress = false;
                            self.indexing_progress = 1.0;
                            self.indexing_phase = "live";
                        }
                    }
                }
            }
        }
    }

    fn install_corpus(&mut self, items: Vec<SearchItem>) {
        self.corpus_id = self.corpus_id.wrapping_add(1);
        self.indexed_count = items.len();
        self.index_memory_bytes = estimate_index_memory_bytes(&items);
        self.changes_added_since_index = 0;
        self.changes_updated_since_index = 0;
        self.changes_deleted_since_index = 0;
        self.first_rows = Some(items.iter().take(VISIBLE_RESULTS_LIMIT).cloned().collect());
        let _ = self
            .search_tx
            .send(SearchWorkerMessage::SetCorpus { items });
    }

    fn cancel_active_search(&mut self) {
        if self.active_search_job.take().is_some() {
            let _ = self.search_tx.send(SearchWorkerMessage::Cancel);
        }
        self.active_search_cursor = 0;
    }

    fn schedule_search_from_current_query(&mut self) {
        if !self.panel_visible {
            self.cancel_active_search();
            self.needs_search_refresh = true;
            return;
        }

        if self.pending_query.is_some() {
            self.needs_search_refresh = true;
            return;
        }
        self.needs_search_refresh = false;

        let q = self.query.trim().to_ascii_lowercase();

        if query_has_incomplete_boolean_logic(&q) && !self.latest_only_mode {
            self.items.clear();
            self.cancel_active_search();
            self.clamp_selected();
            return;
        }

        if q.is_empty() && !self.latest_only_mode {
            if let Some(first_rows) = &self.first_rows {
                self.items.clone_from(first_rows);
                self.cancel_active_search();
                self.clamp_selected();
                return;
            }
        } else {
            self.items.clear();
            self.selected = 0;
        }

        self.search_generation = self.search_generation.wrapping_add(1);
        let generation = self.search_generation;
        self.active_search_job = Some(generation);
        self.active_search_cursor = 0;
        let _ = self.search_tx.send(SearchWorkerMessage::Run {
            generation,
            query: q,
            latest_only_mode: self.latest_only_mode,
            latest_window_secs: self.latest_window_secs,
        });
    }

    fn clamp_selected(&mut self) {
        if self.items.is_empty() {
            self.selected = 0;
        } else {
            self.selected = self.selected.min(self.items.len() - 1);
        }
    }

    fn apply_index_delta(&mut self, upserts: Vec<SearchItem>, deleted_paths: Vec<String>) {
        self.cancel_active_search();
        // A swap-remove can change the first page. Queue future empty searches behind this delta.
        self.first_rows = None;
        self.needs_search_refresh = true;
        let now_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let _ = self.search_tx.send(SearchWorkerMessage::ApplyDelta {
            upserts,
            deleted_paths: deleted_paths
                .into_iter()
                .map(String::into_boxed_str)
                .collect(),
            corpus_id: self.corpus_id,
            tracking_id: self.tracking_enabled.then_some(self.tracking_id),
            now_unix,
        });
    }
}

impl Drop for AppState {
    fn drop(&mut self) {
        if let Some(cancel) = &self.index_cancel {
            cancel.store(true, Ordering::Release);
        }
    }
}

fn path_action_status(action: &str, path: &str, result: Result<(), String>) -> String {
    match result {
        Ok(()) => format!("{action}: {path}"),
        Err(error) => format!("{action} failed: {path}: {error}"),
    }
}

#[cfg(test)]
impl AppState {
    // No hotkeys, tray, indexing, filesystem settings, or native windows in tests.
    pub(crate) fn test_state() -> (Self, mpsc::Receiver<SearchWorkerMessage>) {
        let (search_tx, requests) = mpsc::channel();
        let (_, search_rx) = mpsc::channel();
        (
            Self {
                raw_query: String::new(),
                query: String::new(),
                indexed_count: 0,
                first_rows: Some(Vec::new()),
                corpus_id: 0,
                tracking_id: 0,
                items: Vec::new(),
                selected: 0,
                last_action: String::new(),
                panel_visible: true,
                _hotkey_manager: None,
                _hotkey: None,
                _tray_icon: None,
                menu_toggle_id: None,
                menu_quit_id: None,
                last_toggle_at: None,
                scope: SearchScope::CurrentFolder,
                command_selected: 0,
                index_rx: None,
                run_index_job: |_, _, _, _| {},
                index_cancel: None,
                index_job_counter: 0,
                active_index_job: None,
                indexing_in_progress: false,
                indexing_progress: 0.0,
                indexing_phase: "index",
                index_backend: IndexBackend::Detecting,
                index_memory_bytes: 0,
                visual_progress_test_active: false,
                indexing_is_refresh: false,
                is_elevated: false,
                show_privilege_overlay: false,
                show_quick_help_overlay: false,
                show_about_overlay: false,
                show_startup_about: false,
                startup_about_deadline: None,
                quick_help_selected_action: 0,
                pending_query: None,
                query_edit_counter: 0,
                search_tx,
                search_rx,
                search_generation: 0,
                active_search_job: None,
                active_search_cursor: 0,
                needs_search_refresh: false,
                next_search_refresh_at: Instant::now(),
                latest_only_mode: false,
                latest_window_secs: DEFAULT_LATEST_WINDOW_SECS,
                tracking_enabled: true,
                result_rows: DEFAULT_RESULT_ROWS,
                changes_added_since_index: 0,
                changes_updated_since_index: 0,
                changes_deleted_since_index: 0,
                hotkey_retry_after: None,
                skip_scope_persist_once: true,
                should_exit: false,
                pending_window_mode_request: None,
                pending_renderer_mode_request: None,
            },
            requests,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SearchItemKind, UNKNOWN_TS};

    fn item(path: &str) -> SearchItem {
        SearchItem {
            path: path.into(),
            modified_unix_secs: UNKNOWN_TS,
            kind: SearchItemKind::File,
        }
    }

    #[test]
    fn startup_about_expires_after_two_seconds_while_indexing_continues() {
        let (mut app, _) = AppState::test_state();
        app.show_startup_about = true;
        app.show_privilege_overlay = true;
        app.active_index_job = Some(1);
        let start = Instant::now();
        assert_eq!(
            app.update_startup_about(start),
            Some(Duration::from_secs(2))
        );

        let (tx, rx) = mpsc::channel();
        app.index_rx = Some(rx);
        let mut outcome = TickOutcome {
            visibility_changed: false,
            focus_search: false,
            should_quit: false,
            window_mode_request: None,
            renderer_mode_request: None,
        };
        tx.send(IndexEvent::Progress {
            job_id: 1,
            current: 5,
            total: 10,
            phase: "index",
        })
        .unwrap();
        app.process_index_events(&mut outcome);
        assert_eq!(app.indexing_progress, 0.5);
        assert!(app.indexing_in_progress);
        assert_eq!(
            app.update_startup_about(start + Duration::from_millis(1999)),
            Some(Duration::from_millis(1))
        );
        assert!(app.show_startup_about);

        tx.send(IndexEvent::Done {
            job_id: 1,
            items: vec![item("indexed-during-splash")],
            backend: IndexBackend::WalkDir,
            unavailable_roots: 0,
        })
        .unwrap();
        app.process_index_events(&mut outcome);
        assert!(!app.indexing_in_progress);
        assert_eq!(app.items[0].path.as_ref(), "indexed-during-splash");
        assert!(app.show_startup_about);
        assert_eq!(
            app.update_startup_about(start + Duration::from_secs(2)),
            None
        );
        assert!(!app.show_startup_about);
        assert!(app.show_privilege_overlay);

        app.show_privilege_overlay = false;
        app.apply_raw_query("/about".into(), true);
        app.update_startup_about(start + Duration::from_secs(10));
        assert!(app.show_about_overlay);
        assert!(!app.show_startup_about);
    }

    #[test]
    fn hidden_start_waits_for_first_visible_frame_before_timing_about() {
        let (mut app, _) = AppState::test_state();
        app.show_startup_about = true;
        app.show_quick_help_overlay = true;
        app.panel_visible = false;
        let start = Instant::now();
        assert_eq!(app.update_startup_about(start), None);
        assert!(app.startup_about_deadline.is_none());
        app.panel_visible = true;
        let shown_at = start + Duration::from_secs(10);
        assert_eq!(
            app.update_startup_about(shown_at),
            Some(Duration::from_secs(2))
        );
        app.update_startup_about(shown_at + Duration::from_secs(2));
        assert!(!app.show_startup_about);
        assert!(app.show_quick_help_overlay);
        app.panel_visible = false;
        app.panel_visible = true;
        assert_eq!(
            app.update_startup_about(shown_at + Duration::from_secs(3)),
            None
        );
        assert!(!app.show_startup_about);
    }

    #[test]
    fn hidden_completed_reindex_refreshes_existing_results_on_reopen() {
        let (mut app, _) = AppState::test_state();
        app.panel_visible = false;
        app.items = vec![item("old")];
        app.active_index_job = Some(2);
        let (tx, rx) = mpsc::channel();
        app.index_rx = Some(rx);
        tx.send(IndexEvent::Done {
            job_id: 2,
            items: vec![item("new")],
            backend: IndexBackend::WalkDir,
            unavailable_roots: 0,
        })
        .unwrap();
        let mut outcome = TickOutcome {
            visibility_changed: false,
            focus_search: false,
            should_quit: false,
            window_mode_request: None,
            renderer_mode_request: None,
        };
        app.process_index_events(&mut outcome);
        assert!(app.needs_search_refresh);
        assert!(!app.results_ready());
        app.panel_visible = true;
        app.schedule_search_from_current_query();
        assert_eq!(app.items[0].path.as_ref(), "new");
        assert!(!app.needs_search_refresh);
    }

    #[test]
    fn query_edit_and_active_search_cannot_activate_stale_results() {
        let (mut app, _) = AppState::test_state();
        app.items = vec![item("old")];
        app.on_query_changed("new".into());
        assert!(app.items.is_empty());
        // Even a retained result cannot bypass the pending-query guard.
        app.items = vec![item("old")];
        app.activate_selected_with(|_| panic!("opened during debounce"));
        app.reveal_selected_with(|_| panic!("revealed during debounce"));
        app.apply_raw_query("new".into(), false);
        assert!(app.items.is_empty());
        assert!(app.active_search_job.is_some());
        app.items = vec![item("old")];
        app.activate_selected_with(|_| panic!("opened during search"));
        app.reveal_selected_with(|_| panic!("revealed during search"));
    }

    #[test]
    fn switching_drive_applies_the_query_to_the_new_index() {
        let (mut app, _) = AppState::test_state();
        (app.search_tx, app.search_rx) = crate::search_worker::spawn_search_worker();
        app.run_index_job = |scope, job_id, tx, _| {
            assert_eq!(scope, SearchScope::Drive('D'));
            tx.send(IndexEvent::Done {
                job_id,
                items: vec![item(r"D:\unrelated.txt"), item(r"D:\readme.md")],
                backend: IndexBackend::WalkDir,
                unavailable_roots: 0,
            })
            .unwrap();
        };
        app.on_query_changed("/d: ReadMe".into());
        app.activate_selected_with(|_| panic!("scope command opened a result"));
        assert_eq!(app.scope, SearchScope::Drive('D'));
        assert_eq!(app.raw_query, "ReadMe");
        assert_eq!(app.query, "ReadMe");
        assert!(app.pending_query.is_none());

        let mut outcome = TickOutcome {
            visibility_changed: false,
            focus_search: false,
            should_quit: false,
            window_mode_request: None,
            renderer_mode_request: None,
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.indexing_in_progress {
            assert!(Instant::now() < deadline, "index did not finish");
            app.process_index_events(&mut outcome);
            thread::yield_now();
        }
        let generation = app.active_search_job.expect("query was discarded");
        loop {
            if let SearchEvent::Done {
                generation: completed,
                items,
            } = app.search_rx.recv_timeout(Duration::from_secs(5)).unwrap()
            {
                assert_eq!(completed, generation);
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].path.as_ref(), r"D:\readme.md");
                break;
            }
        }
    }

    #[test]
    fn scope_commands_retain_query_while_already_indexing() {
        for (command, scope) in [
            ("/d: ReadMe", SearchScope::Drive('D')),
            ("/all ReadMe", SearchScope::AllLocalDrives),
            ("/entire ReadMe", SearchScope::EntireCurrentDrive),
        ] {
            let (mut app, requests) = AppState::test_state();
            app.scope = scope;
            app.indexing_in_progress = true;
            app.active_index_job = Some(7);
            app.apply_raw_query(command.into(), true);
            assert_eq!(app.raw_query, "ReadMe", "{command}");
            assert_eq!(app.query, "ReadMe", "{command}");

            let (tx, rx) = mpsc::channel();
            app.index_rx = Some(rx);
            tx.send(IndexEvent::Done {
                job_id: 7,
                items: vec![item("readme.txt"), item("other.txt")],
                backend: IndexBackend::WalkDir,
                unavailable_roots: 0,
            })
            .unwrap();
            let mut outcome = TickOutcome {
                visibility_changed: false,
                focus_search: false,
                should_quit: false,
                window_mode_request: None,
                renderer_mode_request: None,
            };
            app.process_index_events(&mut outcome);
            assert!(
                requests.try_iter().any(|message| matches!(message,
                    SearchWorkerMessage::Run { query, .. } if query == "readme"
                )),
                "{command}"
            );
        }
    }

    #[test]
    fn scope_command_without_query_stays_empty_while_indexing() {
        let (mut app, _) = AppState::test_state();
        app.scope = SearchScope::AllLocalDrives;
        app.indexing_in_progress = true;
        app.apply_raw_query("/all".into(), true);
        assert!(app.raw_query.is_empty());
        assert!(app.query.is_empty());
    }

    #[test]
    fn navigation_targets_results_suggestions_and_quick_help() {
        let (mut app, _) = AppState::test_state();
        app.on_end();
        assert_eq!(app.selected, 0);
        app.items = vec![item("a"), item("b"), item("c")];
        app.on_page_down();
        app.on_move_down();
        assert_eq!(app.selected, 2);
        app.on_move_up();
        assert_eq!(app.selected, 1);
        app.raw_query = "/fu".into();
        app.on_end();
        assert_eq!(app.command_selected, 1);
        app.on_page_up();
        assert_eq!(app.command_selected, 0);
        app.on_move_down();
        app.on_move_down();
        assert_eq!(app.command_selected, 1);
        app.on_home();
        app.show_quick_help_overlay = true;
        app.show_startup_about = false;
        app.on_move_down();
        assert_eq!(app.quick_help_selected_action, 1);
        assert_eq!(app.command_selected, 0);
        app.on_move_up();
        assert_eq!(app.quick_help_selected_action, 0);
        assert_eq!(app.selected, 1);
    }

    #[test]
    fn entering_a_suggestion_runs_only_the_selected_command() {
        let (mut app, _) = AppState::test_state();
        app.on_query_changed("/fu".into());
        app.on_move_down();
        app.activate_selected_with(|_| panic!("opened a result"));
        assert!(matches!(
            app.pending_window_mode_request,
            Some(WindowModeRequest::ToggleFullHeight)
        ));
        assert!(app.raw_query.is_empty());
        assert_eq!(app.command_selected, 0);
        app.on_query_changed("/about /rows:8".into());
        app.activate_selected_with(|_| panic!("opened a result"));
        assert!(!app.show_about_overlay);
        assert_eq!(app.result_rows, 8);
    }

    #[test]
    fn commands_still_execute_during_query_debounce() {
        let (mut app, _) = AppState::test_state();
        app.install_corpus(vec![item("available.txt")]);
        app.on_query_changed("/rows 8".into());
        app.activate_selected_with(|_| panic!("command opened a result"));
        assert_eq!(app.result_rows, 8);
        assert!(matches!(
            app.pending_window_mode_request,
            Some(WindowModeRequest::SetResultRows(8))
        ));
        assert_eq!(app.items[0].path.as_ref(), "available.txt");
    }

    #[test]
    fn failed_open_and_reveal_are_reported_in_status() {
        let (mut app, _) = AppState::test_state();
        app.items = vec![item("missing.txt")];
        app.activate_selected_with(|_| Err("file not found".into()));
        assert_eq!(app.last_action, "Open failed: missing.txt: file not found");
        app.reveal_selected_with(|_| Err("Explorer unavailable".into()));
        assert_eq!(
            app.last_action,
            "Reveal failed: missing.txt: Explorer unavailable"
        );
        app.activate_selected_with(|_| Ok(()));
        assert_eq!(app.last_action, "Open: missing.txt");
    }

    #[test]
    fn replacing_or_dropping_app_cancels_index_jobs() {
        let (mut app, _) = AppState::test_state();
        let first = app.replace_index_cancellation();
        let second = app.replace_index_cancellation();
        assert!(first.load(Ordering::Acquire));
        assert!(!second.load(Ordering::Acquire));
        drop(app);
        assert!(second.load(Ordering::Acquire));
    }

    #[test]
    fn index_is_moved_once_and_live_deltas_send_only_changes() {
        let (mut app, requests) = AppState::test_state();
        let items = vec![item("a"), item("b"), item("c")];
        let original = items.as_ptr();
        app.install_corpus(items);
        let SearchWorkerMessage::SetCorpus { items } = requests.recv().unwrap() else {
            panic!("expected initial index");
        };
        assert_eq!(
            items.as_ptr(),
            original,
            "index must be moved to the worker"
        );
        app.apply_index_delta(
            vec![item("b"), item("new")],
            vec!["a".into(), "missing".into()],
        );
        let mut deltas = 0;
        for request in requests.try_iter() {
            match request {
                SearchWorkerMessage::ApplyDelta {
                    upserts,
                    deleted_paths,
                    ..
                } => {
                    assert_eq!(upserts.len(), 2);
                    assert_eq!(deleted_paths.len(), 2);
                    deltas += 1;
                }
                SearchWorkerMessage::SetCorpus { .. } => panic!("delta copied entire corpus"),
                _ => {}
            }
        }
        assert_eq!(deltas, 1);
        assert!(app.needs_search_refresh);
        app.activate_selected_with(|_| panic!("activated stale live result"));
    }
    #[test]
    fn worker_keeps_empty_results_and_change_counts_current_after_deletion() {
        let (mut app, _) = AppState::test_state();
        (app.search_tx, app.search_rx) = crate::search_worker::spawn_search_worker();
        app.install_corpus(vec![item("a"), item("b"), item("c")]);
        app.schedule_search_from_current_query();
        assert_eq!(app.items[0].path.as_ref(), "a");
        app.apply_index_delta(
            vec![item("b"), item("new")],
            vec!["a".into(), "missing".into()],
        );
        app.schedule_search_from_current_query();
        assert!(!app.results_ready());
        while app.active_search_job.is_some() {
            let event = app.search_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            app.handle_search_event(event);
        }
        assert_eq!(app.indexed_count, 3);
        assert_eq!(
            app.index_memory_bytes,
            estimate_index_memory_bytes(&app.items)
        );
        assert_eq!(
            (
                app.changes_added_since_index,
                app.changes_updated_since_index,
                app.changes_deleted_since_index
            ),
            (1, 1, 1)
        );
        assert_eq!(
            app.items
                .iter()
                .map(|item| item.path.as_ref())
                .collect::<Vec<_>>(),
            ["c", "b", "new"]
        );
        assert!(app.results_ready());
    }

    #[test]
    fn tracking_toggle_replaces_an_inflight_empty_query_after_a_delta() {
        let (mut app, requests) = AppState::test_state();
        app.first_rows = None;
        app.apply_raw_query("/track".into(), false);
        let old = app.active_search_job.unwrap();
        assert!(matches!(
            requests.try_recv(),
            Ok(SearchWorkerMessage::Run { .. })
        ));

        app.activate_selected_with(|_| panic!("opened a stale result"));
        assert!(matches!(
            requests.try_recv(),
            Ok(SearchWorkerMessage::Cancel)
        ));
        assert!(matches!(
            requests.try_recv(),
            Ok(SearchWorkerMessage::ClearRecentEvents)
        ));
        let new = app.active_search_job.unwrap();
        assert_ne!(new, old);
        assert!(
            matches!(requests.try_recv(), Ok(SearchWorkerMessage::Run { generation, .. }) if generation == new)
        );
        app.handle_search_event(SearchEvent::Done {
            generation: old,
            items: vec![item("stale")],
        });
        assert!(!app.results_ready());
        app.handle_search_event(SearchEvent::Done {
            generation: new,
            items: vec![item("current")],
        });
        assert!(app.results_ready());
        assert_eq!(&*app.items[0].path, "current");
    }

    #[test]
    fn delayed_delta_respects_tracking_reset_and_corpus_replacement() {
        let (mut app, _) = AppState::test_state();
        app.install_corpus(vec![item("old")]);
        let corpus_id = app.corpus_id;
        let tracking_id = Some(app.tracking_id);
        let delta = || SearchEvent::DeltaApplied {
            corpus_id,
            tracking_id,
            total: 2,
            stats: crate::corpus::DeltaStats {
                added: 1,
                bytes_added: 50,
                ..Default::default()
            },
        };
        let bytes = app.index_memory_bytes;
        app.execute_command(Command::ToggleTracking);
        app.execute_command(Command::ToggleTracking);
        app.handle_search_event(delta());
        assert_eq!(app.index_memory_bytes, bytes + 50);
        assert_eq!(app.changes_added_since_index, 0);
        assert_eq!(app.last_action, "Tracking enabled");
        app.install_corpus(vec![item("replacement")]);
        let replaced_bytes = app.index_memory_bytes;
        app.handle_search_event(delta());
        assert_eq!(app.indexed_count, 1);
        assert_eq!(app.index_memory_bytes, replaced_bytes);
    }
}

fn init_hotkey() -> Result<(Option<GlobalHotKeyManager>, Option<HotKey>), String> {
    let manager = GlobalHotKeyManager::new().map_err(|e| e.to_string())?;
    let hotkey = HotKey::new(Some(Modifiers::empty()), Code::Backquote);

    manager.register(hotkey).map_err(|e| e.to_string())?;

    Ok((Some(manager), Some(hotkey)))
}

fn init_tray() -> Result<TrayInit, String> {
    let icon = build_tray_icon()?;
    let menu = Menu::new();
    let toggle = MenuItem::new("Show/Hide", true, None);
    let quit = MenuItem::new("Quit", true, None);

    menu.append(&toggle).map_err(|e| e.to_string())?;
    menu.append(&quit).map_err(|e| e.to_string())?;

    let tray = TrayIconBuilder::new()
        .with_tooltip("RustSearch")
        .with_icon(icon)
        .with_menu(Box::new(menu))
        .build()
        .map_err(|e| e.to_string())?;

    Ok((
        Some(tray),
        Some(toggle.id().clone()),
        Some(quit.id().clone()),
    ))
}

fn build_tray_icon() -> Result<Icon, String> {
    let width = 16;
    let height = 16;
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);

    for y in 0..height {
        for x in 0..width {
            let edge = x == 0 || x == width - 1 || y == 0 || y == height - 1;
            let body = x == y || (x + y) == (width - 1);

            let (r, g, b, a) = if edge {
                (26, 35, 46, 255)
            } else if body {
                (125, 207, 255, 255)
            } else {
                (15, 19, 24, 255)
            };

            rgba.extend_from_slice(&[r, g, b, a]);
        }
    }

    Icon::from_rgba(rgba, width, height).map_err(|e| e.to_string())
}
