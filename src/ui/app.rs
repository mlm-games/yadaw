use crate::audio_state::AudioState;
use crate::config::Config;
use crate::constants::{DAWPROJECT_EXTENSION, DEFAULT_MIN_PROJECT_BEATS};
use crate::edit_actions::EditProcessor;
use crate::error::{ResultExt, UserNotification, common};
use crate::input::InputManager;
use crate::input::actions::{ActionContext, AppAction};
use crate::messages::{AudioCommand, PluginParamInfo, UIUpdate, UiRx, UiTx};
use crate::midi_import::ImportedTrack;
use crate::midi_input::MidiInputHandler;
use crate::model::automation::AutomationTarget;
use crate::model::clip::MidiPattern;
use crate::model::track::TrackType;
use crate::model::{AudioClip, MidiClip, MidiNote, Track};
use crate::paths::{current_theme_path, custom_themes_path, shortcuts_path};
use crate::performance::PerformanceMonitor;
use crate::project::{AppState, AppStateSnapshot, ClipLocation};
use crate::project_manager::ProjectManager;
use crate::ui::dialogs::{read_picked_bytes, write_picked_bytes};
use yadaw_plugin_api::{BackendKind, UnifiedPluginInfo};

use crate::track_manager::{TrackManager, UITrackType};
use crate::transport::Transport;
use flume::Sender;

use ahash::HashMap;
use eframe::egui;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use web_time::{Duration, Instant};
use web_workers::sync::Mutex;

pub enum ActiveEditTarget {
    Clips,
    Notes,
}

pub struct YadawApp {
    // Core state
    pub(super) state: Arc<Mutex<AppState>>,
    pub(super) audio_state: Arc<AudioState>,
    pub(super) command_tx: Sender<AudioCommand>,
    pub(super) ui_rx: UiRx,
    pub(super) ui_tx: UiTx,

    // Configuration
    pub(super) config: Config,
    pub(super) theme_manager: super::theme::ThemeManager,

    // UI Components
    pub(super) transport_ui: super::transport::TransportUI,
    pub(super) tracks_ui: super::tracks::TracksPanel,
    pub(super) timeline_ui: super::timeline::TimelineView,
    pub(super) mixer_ui: super::mixer::MixerWindow,
    pub(super) menu_bar: super::menu_bar::MenuBar,
    pub(super) piano_roll_view: super::piano_roll_view::PianoRollView,
    pub(super) tempo_track_ui: super::tempo_track::TempoTrackUI,

    // Dialogs
    pub(super) dialogs: super::dialogs::DialogManager,

    // Plugin management
    pub(super) available_plugins: HashMap<String, UnifiedPluginInfo>,
    pub(super) selected_track_for_plugin: Option<u64>,
    pub(super) clap_param_meta: std::collections::HashMap<(u64, usize), Vec<PluginParamInfo>>,

    // Selection state
    pub(super) selected_track: u64,
    pub(super) selected_tracks: Vec<u64>,
    pub(super) selected_group: Option<u64>,
    pub(super) selected_pattern: u64,
    pub(super) selected_clips: Vec<u64>,

    // Undo/Redo
    pub(super) undo_stack: VecDeque<AppStateSnapshot>,
    pub(super) redo_stack: VecDeque<AppStateSnapshot>,

    // Other state
    pub(super) project_path: Option<String>,
    pub(super) clipboard: Option<Vec<AudioClip>>,
    pub(super) midi_clipboard: Option<Vec<MidiClip>>,
    pub(super) show_performance: bool,
    pub(super) performance_monitor: PerformanceMonitor,
    pub(super) track_manager: TrackManager,
    pub(super) project_manager: ProjectManager,

    // Touch support
    touch_state: TouchState,

    pub input_manager: InputManager,

    pub(super) note_clipboard: Option<Vec<MidiNote>>,
    pub(super) active_edit_target: ActiveEditTarget,
    pub last_real_metrics_at: Option<Instant>,

    pub is_recording_ui: bool,

    last_autosave: Instant,
    autosave_interval: Duration,
    pub show_close_confirmation: bool,

    pub midi_input_handler: Option<Arc<MidiInputHandler>>,
    pub available_midi_ports: Vec<String>,

    pub last_active_clip_per_track: HashMap<u64, u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FileDialogPurpose {
    None,
    OpenProject,
    SaveProject,
    ImportAudio,
    ExportAudio,
    BrowsePluginPath,
    SaveTheme,
    LoadTheme,
    LoadLayout,
    SaveLayout,
}

#[allow(dead_code)] // reserved for touch gesture state (not wired yet)
struct TouchState {
    last_touch_pos: Option<egui::Pos2>,
    pinch_distance: Option<f32>,
    gesture_start_time: Option<Instant>,
    tap_times: Vec<Instant>,
}

impl YadawApp {
    pub fn new(
        state: Arc<Mutex<AppState>>,
        audio_state: Arc<AudioState>,
        command_tx: Sender<AudioCommand>,
        ui_rx: UiRx,
        ui_tx: UiTx,
        available_plugins: Vec<UnifiedPluginInfo>,
        config: Config,
        midi_input_handler: Option<Arc<MidiInputHandler>>,
    ) -> Self {
        let transport = Transport::new(audio_state.clone(), command_tx.clone());
        let theme = match config.ui.theme {
            crate::config::Theme::Dark => super::theme::Theme::Dark,
            crate::config::Theme::Light => super::theme::Theme::Light,
        };
        let mut theme_manager = super::theme::ThemeManager::new(theme);

        let initial_track_id = {
            let state_guard = state.lock_sync();
            state_guard.track_order.first().copied().unwrap_or(0)
        };
        let available_plugins_map = available_plugins
            .into_iter()
            .map(|p| (p.uri.clone(), p))
            .collect();

        let available_midi_ports = {
            midi_input_handler
                .as_ref()
                .map(|h| h.list_ports())
                .unwrap_or_default()
        };

        let mut input_manager = InputManager::new();

        let mut project_manager = ProjectManager::new();

        if let Some(data) = crate::wasm_persist::read_config_string(
            crate::paths::opfs::FILE_CUSTOM_THEMES,
            &custom_themes_path(),
        ) {
            if let Ok(themes) = serde_json::from_str(&data) {
                theme_manager.set_custom_themes(themes);
            }
        }

        if let Some(data) = crate::wasm_persist::read_config_string(
            crate::paths::opfs::FILE_CURRENT_THEME,
            &current_theme_path(),
        ) {
            let _ = theme_manager.set_current_theme_from_json(&data);
        }

        if let Some(data) = crate::wasm_persist::read_config_string(
            crate::paths::opfs::FILE_SHORTCUTS,
            &shortcuts_path(),
        ) {
            let _ = input_manager.load_shortcuts_from_json(&data);
        }

        project_manager.set_auto_save(config.behavior.auto_save);

        Self {
            transport_ui: super::transport::TransportUI::new(transport),
            tracks_ui: super::tracks::TracksPanel::new(),
            timeline_ui: super::timeline::TimelineView::new(),
            mixer_ui: super::mixer::MixerWindow::new(),
            menu_bar: super::menu_bar::MenuBar::new(),
            piano_roll_view: super::piano_roll_view::PianoRollView::new(),
            tempo_track_ui: super::tempo_track::TempoTrackUI::default(),
            dialogs: super::dialogs::DialogManager::new(),
            theme_manager,

            state,
            audio_state,
            command_tx,
            ui_rx,
            ui_tx,
            config: config.clone(),
            available_plugins: available_plugins_map,
            clap_param_meta: std::collections::HashMap::new(),

            selected_track: initial_track_id,
            selected_tracks: vec![initial_track_id],
            selected_group: None,
            selected_pattern: 0,
            selected_clips: Vec::new(),
            selected_track_for_plugin: None,

            undo_stack: VecDeque::new(),
            redo_stack: VecDeque::new(),

            project_path: None,
            clipboard: None,
            midi_clipboard: None,
            note_clipboard: None,

            active_edit_target: ActiveEditTarget::Clips,

            show_performance: false,
            performance_monitor: PerformanceMonitor::new(),
            track_manager: TrackManager::new(),
            project_manager,

            touch_state: TouchState {
                last_touch_pos: None,
                pinch_distance: None,
                gesture_start_time: None,
                tap_times: Vec::new(),
            },

            input_manager,
            last_real_metrics_at: None,
            is_recording_ui: false,

            last_autosave: Instant::now(),
            autosave_interval: Duration::from_secs(
                config.behavior.auto_save_interval_minutes as u64 * 60,
            ),
            show_close_confirmation: false,

            midi_input_handler,
            available_midi_ports,

            last_active_clip_per_track: HashMap::default(),
        }
    }

    // Core functionality methods
    pub fn push_undo(&mut self) {
        let state = self.state.lock_sync();
        self.undo_stack.push_back(state.snapshot());
        self.redo_stack.clear();

        if self.undo_stack.len() > 100 {
            self.undo_stack.pop_front();
        }

        self.project_manager.mark_dirty();
    }

    pub fn undo(&mut self) {
        if let Some(snapshot) = self.undo_stack.pop_back() {
            let mut state = self.state.lock_sync();
            let current = state.snapshot();
            self.redo_stack.push_back(current);
            state.restore(snapshot);
            crate::project::publish_project_settings(&state, &self.audio_state);
            drop(state);

            self.sync_views_after_model_change();
            let _ = self.command_tx.send(AudioCommand::UpdateTracks);
        }
    }

    pub fn redo(&mut self) {
        if let Some(snapshot) = self.redo_stack.pop_back() {
            let mut state = self.state.lock_sync();
            let current = state.snapshot();
            self.undo_stack.push_back(current);
            state.restore(snapshot);
            crate::project::publish_project_settings(&state, &self.audio_state);
            drop(state);

            self.sync_views_after_model_change();
            let _ = self.command_tx.send(AudioCommand::UpdateTracks);
        }
    }

    // Track management
    pub fn add_audio_track(&mut self) {
        self.push_undo();
        let mut state = self.state.lock_sync();
        let track_id = state.fresh_id();
        let mut track = self.track_manager.create_track(UITrackType::Audio, None);
        track.id = track_id;
        state.track_order.push(track_id);
        state.tracks.insert(track_id, track);
        state.ensure_ids();

        drop(state);
        self.select_track(track_id);

        let _ = self.command_tx.send(AudioCommand::UpdateTracks);
    }

    pub fn add_midi_track(&mut self) {
        self.push_undo();
        let mut state = self.state.lock_sync();
        let track_id = state.fresh_id();
        let mut track = self.track_manager.create_track(UITrackType::Midi, None);
        track.id = track_id;
        state.track_order.push(track_id);
        state.tracks.insert(track_id, track);
        state.ensure_ids();

        drop(state);
        self.select_track(track_id);

        let _ = self.command_tx.send(AudioCommand::UpdateTracks);
    }

    pub fn add_bus_track(&mut self) {
        self.push_undo();
        let mut state = self.state.lock_sync();
        let track_id = state.fresh_id();
        let mut track = self.track_manager.create_track(UITrackType::Bus, None);
        track.id = track_id;
        state.track_order.push(track_id);
        state.tracks.insert(track_id, track);
        state.ensure_ids();
        drop(state);
        let _ = self.command_tx.send(AudioCommand::UpdateTracks);
    }

    pub fn add_automation_lane_by_id(&mut self, track_id: u64, target: AutomationTarget) {
        self.push_undo();
        let _ = self
            .command_tx
            .send(AudioCommand::AddAutomationPoint(track_id, target, 0.0, 0.5));
    }

    pub fn show_plugin_browser_for_track(&mut self, track_id: u64) {
        self.selected_track_for_plugin = Some(track_id);
        self.dialogs.show_plugin_browser();
    }

    pub fn open_plugin_editor(&mut self, track_id: u64, plugin_id: u64) {
        if self
            .command_tx
            .send(AudioCommand::OpenPluginEditor(track_id, plugin_id))
            .is_err()
        {
            self.dialogs
                .show_error("Failed to send open-editor command");
        }
    }

    // Update clipboard operations to use IDs
    pub fn cut_selected(&mut self) {
        self.copy_selected();
        self.delete_selected();
    }

    /// Copy selected clips (ID-based)
    pub fn copy_selected(&mut self) {
        let state = self.state.lock_sync();
        let mut audio = Vec::new();
        let mut midi = Vec::new();

        for &clip_id in &self.selected_clips {
            if let Some((track, loc)) = state.find_clip(clip_id) {
                match loc {
                    crate::project::ClipLocation::Midi(idx) => {
                        if let Some(clip) = track.midi_clips.get(idx) {
                            midi.push(state.materialize_midi_clip(clip));
                        }
                    }
                    crate::project::ClipLocation::Audio(idx) => {
                        if let Some(clip) = track.audio_clips.get(idx) {
                            audio.push(clip.clone());
                        }
                    }
                }
            }
        }

        self.clipboard = if audio.is_empty() { None } else { Some(audio) };
        self.midi_clipboard = if midi.is_empty() { None } else { Some(midi) };
    }

    pub fn duplicate_selected_track(&mut self) {
        self.push_undo();

        let new_track_id = {
            let mut state = self.state.lock_sync();

            if let Some(track) = state.tracks.get(&self.selected_track).cloned() {
                // Resolve each MIDI clip's notes from pattern into clip.notes before duplicating
                let mut resolved = track.clone();
                for mc in &mut resolved.midi_clips {
                    *mc = state.materialize_midi_clip(mc);
                }

                let mut new_track = self.track_manager.duplicate_track(&resolved);
                let new_track_id = state.fresh_id();
                new_track.id = new_track_id;

                // Insert after current track in order
                if let Some(pos) = state
                    .track_order
                    .iter()
                    .position(|&id| id == self.selected_track)
                {
                    state.track_order.insert(pos + 1, new_track_id);
                } else {
                    state.track_order.push(new_track_id);
                }

                state.tracks.insert(new_track_id, new_track);
                state.ensure_ids();

                Some(new_track_id)
            } else {
                None
            }
        };

        if let Some(track_id) = new_track_id {
            self.select_track(track_id);
        }

        let _ = self.command_tx.send(AudioCommand::UpdateTracks);
        let _ = self.command_tx.send(AudioCommand::RebuildAllRtChains);
    }

    pub fn delete_selected_track(&mut self) {
        let state = self.state.lock_sync();
        if state.track_order.len() <= 1 {
            drop(state);
            self.dialogs.show_message("Cannot delete the last track");
            return;
        }
        drop(state);

        self.push_undo();

        let new_selected = {
            let mut state = self.state.lock_sync();

            if let Some(pos) = state
                .track_order
                .iter()
                .position(|&id| id == self.selected_track)
            {
                state.track_order.remove(pos);
                state.tracks.remove(&self.selected_track);

                // Remove clips from index
                state
                    .clips_by_id
                    .retain(|_, clip_ref| clip_ref.track_id != self.selected_track);

                let new_selected = if pos > 0 {
                    state.track_order.get(pos - 1).copied()
                } else {
                    state.track_order.first().copied()
                };

                new_selected
            } else {
                None
            }
        };

        if let Some(track_id) = new_selected {
            self.select_track(track_id);
        }
        let _ = self.command_tx.send(AudioCommand::UpdateTracks);
    }

    pub fn paste_at_playhead(&mut self) {
        let beat = {
            let position = self.audio_state.get_position();
            self.state.lock_sync().position_to_beats(position)
        };
        self.paste_at_beat(self.selected_track, beat);
    }

    pub fn paste_at_beat(&mut self, track_id: u64, beat: f64) {
        self.push_undo();

        let midi_clipboard = self.midi_clipboard.clone();
        let audio_clipboard = self.clipboard.clone();

        let is_midi_track = self
            .state
            .lock_sync()
            .tracks
            .get(&track_id)
            .map_or(false, |t| matches!(t.track_type, TrackType::Midi));

        let mut prepared_midi = Vec::new();
        let mut prepared_audio = Vec::new();

        if is_midi_track {
            if let Some(clips) = midi_clipboard {
                let origin = clips
                    .iter()
                    .map(|c| c.start_beat)
                    .fold(f64::INFINITY, f64::min);
                let origin = if origin.is_finite() { origin } else { 0.0 };
                for mut clip in clips {
                    clip.start_beat = beat + (clip.start_beat - origin);
                    clip.id = 0;
                    clip.pattern_id = None; // notes already materialized in clipboard
                    for n in &mut clip.notes {
                        n.id = 0;
                    }
                    prepared_midi.push(clip);
                }
            }
        } else if let Some(clips) = audio_clipboard {
            let origin = clips
                .iter()
                .map(|c| c.start_beat)
                .fold(f64::INFINITY, f64::min);
            let origin = if origin.is_finite() { origin } else { 0.0 };
            for mut clip in clips {
                clip.start_beat = beat + (clip.start_beat - origin);
                clip.id = 0;
                prepared_audio.push(clip);
            }
        }

        if prepared_midi.is_empty() && prepared_audio.is_empty() {
            return;
        }

        {
            let mut state = self.state.lock_sync();
            if let Some(track) = state.tracks.get_mut(&track_id) {
                if is_midi_track {
                    track.midi_clips.extend(prepared_midi);
                } else {
                    track.audio_clips.extend(prepared_audio);
                }
            }
            state.ensure_ids(); // assigns clip/pattern/note ids + rebuilds index
        }

        let _ = self.command_tx.send(AudioCommand::UpdateTracks);
    }

    /// Delete selected clips (ID-based)
    pub fn delete_selected(&mut self) {
        if self.selected_clips.is_empty() {
            return;
        }

        self.push_undo();

        self.last_active_clip_per_track
            .retain(|_, v| !self.selected_clips.contains(v));

        if let Some(curr) = self.piano_roll_view.selected_clip {
            if self.selected_clips.contains(&curr) {
                self.piano_roll_view.selected_clip = None;
            }
        }

        let clip_ids = self.selected_clips.clone();
        let mut state = self.state.lock_sync();

        for clip_id in clip_ids {
            if let Some((track, loc)) = state.find_clip_mut(clip_id) {
                match loc {
                    crate::project::ClipLocation::Midi(idx) => {
                        track.midi_clips.remove(idx);
                    }
                    crate::project::ClipLocation::Audio(idx) => {
                        track.audio_clips.remove(idx);
                    }
                }
                state.clips_by_id.remove(&clip_id);
            }
        }

        self.selected_clips.clear();
        drop(state);
        let _ = self.command_tx.send(AudioCommand::UpdateTracks);
    }

    // Selection
    pub fn select_all(&mut self) {
        let state = self.state.lock_sync();
        self.selected_clips.clear();

        for track in state.tracks.values() {
            for clip in &track.audio_clips {
                if clip.id != 0 {
                    self.selected_clips.push(clip.id);
                }
            }
            for clip in &track.midi_clips {
                if clip.id != 0 {
                    self.selected_clips.push(clip.id);
                }
            }
        }
    }

    pub fn deselect_all(&mut self) {
        self.selected_clips.clear();
    }

    pub fn clear_track_selection(&mut self) {
        self.selected_tracks.clear();
        self.selected_group = None;
    }

    // Project management
    pub fn new_project(&mut self) {
        let mut state = self.state.lock_sync();
        *state = AppState::default();
        drop(state);

        self.project_path = None;
        self.select_track(0);
        self.selected_clips.clear();
        self.undo_stack.clear();
        self.redo_stack.clear();

        let _ = self.command_tx.send(AudioCommand::UpdateTracks);
    }

    pub fn save_project(&mut self) {
        let save_path = &self.project_path.clone();

        if let Some(path) = save_path {
            self.save_project_to_path(Path::new(path));
        } else {
            self.dialogs.show_save_dialog();
        }
    }

    pub fn save_project_to_path(&mut self, path: &Path) {
        let live_bpm = self.audio_state.bpm.load();
        let live_loop_start = self.audio_state.loop_start.load();
        let live_loop_end = self.audio_state.loop_end.load();
        let live_loop_enabled = self.audio_state.loop_enabled.load(Ordering::Relaxed);

        let save_result = {
            let mut state = self.state.lock_sync();
            state.bpm = live_bpm;
            state.loop_start = live_loop_start;
            state.loop_end = live_loop_end;
            state.loop_enabled = live_loop_enabled;

            self.project_manager.save_project(&state, path)
        };

        save_result
            .map_err(common::project_save_failed)
            .map(|_| {
                self.project_path = Some(path.to_string_lossy().to_string());
                self.dialogs.show_success("Project saved successfully");
            })
            .notify_user(&mut self.dialogs);
    }

    pub fn load_project_from_path(&mut self, path: &Path) {
        self.project_manager
            .load_project(path)
            .map_err(common::project_load_failed)
            .map(|project| {
                let mut state = self.state.lock_sync();
                state.load_project(project);

                crate::project::publish_project_settings(&state, &self.audio_state);

                self.transport_ui.bpm_input = format!("{:.1}", state.bpm);
                self.transport_ui.loop_start_input = format!("{:.1}", state.loop_start);
                self.transport_ui.loop_end_input = format!("{:.1}", state.loop_end);

                state.ensure_ids();
                drop(state);

                self.project_path = Some(path.to_string_lossy().to_string());
                self.select_track(0);
                self.selected_clips.clear();
                self.undo_stack.clear();
                self.redo_stack.clear();

                let _ = self.command_tx.send(AudioCommand::UpdateTracks);
                let _ = self.command_tx.send(AudioCommand::RebuildAllRtChains);

                self.hydrate_audio_cache();
            })
            .notify_user(&mut self.dialogs);
    }

    pub fn import_dawproject_dialog(&mut self) {
        self.dialogs.show_import_dawproject();
    }

    pub fn export_dawproject_dialog(&mut self) {
        self.dialogs.show_export_dawproject();
    }

    /// Reads a `.dawproject` from a picked file and replaces the project.
    pub fn import_dawproject_file(&mut self, file: &crate::file_picker::PlatformFile) {
        let bytes = match read_picked_bytes(file) {
            Some(bytes) => bytes,
            None => {
                self.dialogs
                    .show_error("Failed to read the selected DAWproject file");
                return;
            }
        };
        self.import_dawproject_bytes(bytes);
    }

    pub fn import_dawproject_bytes(&mut self, bytes: Vec<u8>) {
        let resolve = |backend: BackendKind, device_id: &str, device_name: &str| {
            self.available_plugins
                .iter()
                .find(|(_, info)| {
                    info.backend == backend
                        && match backend {
                            BackendKind::Clap => info.uri.split('#').next_back() == Some(device_id),
                            _ => {
                                info.uri == device_id || info.name.eq_ignore_ascii_case(device_name)
                            }
                        }
                })
                .map(|(uri, _)| uri.clone())
        };

        let (project, report) = match crate::dawproject::import(&bytes, &resolve) {
            Ok(result) => result,
            Err(e) => {
                self.dialogs
                    .show_error(&format!("Failed to import DAWproject: {e}"));
                return;
            }
        };

        {
            let mut state = self.state.lock_sync();
            state.load_project(project);
            crate::project::publish_project_settings(&state, &self.audio_state);
            self.transport_ui.bpm_input = format!("{:.1}", state.bpm);
            state.ensure_ids();
        }

        self.project_path = None;
        self.select_track(0);
        self.selected_clips.clear();
        self.undo_stack.clear();
        self.redo_stack.clear();

        let _ = self.command_tx.send(AudioCommand::UpdateTracks);
        let _ = self.command_tx.send(AudioCommand::RebuildAllRtChains);

        self.hydrate_audio_cache();

        let message = if report.notes.is_empty() {
            format!("Imported DAWproject: {}", report.summary)
        } else {
            format!(
                "Imported DAWproject: {}\n\n{}",
                report.summary,
                report.notes.join("\n")
            )
        };
        self.dialogs.show_info(&message);
    }

    /// Writes the current project as a `.dawproject` to a picked destination.
    pub fn export_dawproject_file(&mut self, file: &crate::file_picker::PlatformFile) {
        let live_bpm = self.audio_state.bpm.load();
        let exported = {
            let mut state = self.state.lock_sync();
            state.bpm = live_bpm;
            crate::dawproject::export(&state.to_project())
        };
        let (bytes, report) = match exported {
            Ok(result) => result,
            Err(e) => {
                self.dialogs
                    .show_error(&format!("Failed to export DAWproject: {e}"));
                return;
            }
        };

        if let Err(e) = write_picked_bytes(file, &bytes, DAWPROJECT_EXTENSION) {
            self.dialogs
                .show_error(&format!("Failed to write DAWproject: {e}"));
            return;
        }

        let message = if report.notes.is_empty() {
            format!("Exported DAWproject: {}", report.summary)
        } else {
            format!(
                "Exported DAWproject: {}\n\n{}",
                report.summary,
                report.notes.join("\n")
            )
        };
        self.dialogs.show_info(&message);
    }

    // Audio operations
    pub fn normalize_selected(&mut self) {
        if self.selected_clips.is_empty() {
            return;
        }
        self.push_undo();

        let mut state = self.state.lock_sync();
        for &clip_id in &self.selected_clips {
            if let Some((track, loc)) = state.find_clip_mut(clip_id) {
                if let crate::project::ClipLocation::Audio(idx) = loc {
                    if let Some(clip) = track.audio_clips.get_mut(idx) {
                        let peak = clip.samples.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
                        if peak > 0.0 {
                            let gain = crate::constants::NORMALIZE_TARGET_LINEAR / peak;
                            for s in Arc::make_mut(&mut clip.samples) {
                                *s *= gain;
                            }
                        }
                    }
                }
            }
        }
        drop(state);
        let _ = self.command_tx.send(AudioCommand::UpdateTracks);
    }

    pub fn reverse_selected(&mut self) {
        if self.selected_clips.is_empty() {
            return;
        }
        self.push_undo();

        let mut state = self.state.lock_sync();
        for &clip_id in &self.selected_clips {
            if let Some((track, loc)) = state.find_clip_mut(clip_id) {
                if let crate::project::ClipLocation::Audio(idx) = loc {
                    if let Some(clip) = track.audio_clips.get_mut(idx) {
                        Arc::make_mut(&mut clip.samples).reverse();
                    }
                }
            }
        }
        drop(state);
        let _ = self.command_tx.send(AudioCommand::UpdateTracks);
    }

    pub fn set_warp_mode_for_selected_audio(&mut self, enabled: bool) -> usize {
        self.set_warp_mode_for_audio_clips(enabled, None)
    }

    pub fn selected_audio_warp_stats(&self) -> (usize, usize) {
        let state = self.state.lock_sync();
        let mut selected_audio = 0usize;
        let mut selected_warped = 0usize;

        for &clip_id in &self.selected_clips {
            if let Some((track, ClipLocation::Audio(idx))) = state.find_clip(clip_id)
                && let Some(clip) = track.audio_clips.get(idx)
            {
                selected_audio += 1;
                if clip.warp_mode {
                    selected_warped += 1;
                }
            }
        }

        (selected_audio, selected_warped)
    }

    pub fn set_warp_mode_for_audio_clip(&mut self, clip_id: u64, enabled: bool) -> usize {
        self.set_warp_mode_for_audio_clips(enabled, Some(clip_id))
    }

    fn set_warp_mode_for_audio_clips(
        &mut self,
        enabled: bool,
        fallback_clip: Option<u64>,
    ) -> usize {
        let mut targets = Vec::new();

        {
            let state = self.state.lock_sync();

            for &clip_id in &self.selected_clips {
                if let Some((track, ClipLocation::Audio(idx))) = state.find_clip(clip_id)
                    && let Some(clip) = track.audio_clips.get(idx)
                    && clip.warp_mode != enabled
                {
                    targets.push(clip_id);
                }
            }

            if targets.is_empty()
                && let Some(clip_id) = fallback_clip
                && let Some((track, ClipLocation::Audio(idx))) = state.find_clip(clip_id)
                && let Some(clip) = track.audio_clips.get(idx)
                && clip.warp_mode != enabled
            {
                targets.push(clip_id);
            }
        }

        targets.sort_unstable();
        targets.dedup();

        if targets.is_empty() {
            return 0;
        }

        self.push_undo();
        for clip_id in &targets {
            let _ = self
                .command_tx
                .send(AudioCommand::SetAudioClipWarpMode(*clip_id, enabled));
        }

        targets.len()
    }

    pub fn apply_fade_in(&mut self) {
        if self.selected_clips.is_empty() {
            return;
        }
        self.push_undo();

        let mut state = self.state.lock_sync();
        let bpm = state.bpm;
        for &clip_id in &self.selected_clips {
            if let Some((track, loc)) = state.find_clip_mut(clip_id) {
                if let crate::project::ClipLocation::Audio(idx) = loc {
                    if let Some(clip) = track.audio_clips.get_mut(idx) {
                        EditProcessor::apply_fade_in(clip, 0.25, bpm);
                    }
                }
            }
        }
        drop(state);
        let _ = self.command_tx.send(AudioCommand::UpdateTracks);
    }

    pub fn apply_fade_out(&mut self) {
        if self.selected_clips.is_empty() {
            return;
        }
        self.push_undo();

        let mut state = self.state.lock_sync();
        let bpm = state.bpm;
        for &clip_id in &self.selected_clips {
            if let Some((track, loc)) = state.find_clip_mut(clip_id) {
                if let crate::project::ClipLocation::Audio(idx) = loc {
                    if let Some(clip) = track.audio_clips.get_mut(idx) {
                        EditProcessor::apply_fade_out(clip, 0.25, bpm);
                    }
                }
            }
        }
        drop(state);
        let _ = self.command_tx.send(AudioCommand::UpdateTracks);
    }

    pub fn split_selected_at_playhead(&mut self) {
        if self.selected_clips.is_empty() {
            return;
        }
        self.push_undo();

        let current_beat = {
            let position = self.audio_state.get_position();
            self.state.lock_sync().position_to_beats(position)
        };

        let selected_clips = self.selected_clips.clone();
        let split_commands: Vec<AudioCommand> = {
            let state = self.state.lock_sync();
            selected_clips
                .into_iter()
                .filter_map(|clip_id| {
                    state.find_clip(clip_id).map(|(_, loc)| match loc {
                        crate::project::ClipLocation::Midi(_) => AudioCommand::SplitMidiClip {
                            clip_id,
                            position: current_beat,
                        },
                        crate::project::ClipLocation::Audio(_) => AudioCommand::SplitAudioClip {
                            clip_id,
                            position: current_beat,
                        },
                    })
                })
                .collect()
        };

        for cmd in split_commands {
            let _ = self.command_tx.send(cmd);
        }
    }

    pub fn set_loop_to_selection(&mut self) {
        self.push_undo();

        if self.selected_clips.is_empty() {
            // Use visible timeline region
            let visible_start = self.timeline_ui.scroll_x / self.timeline_ui.zoom_x;
            let visible_end = visible_start + (800.0 / self.timeline_ui.zoom_x);

            self.audio_state.loop_start.store(visible_start as f64);
            self.audio_state.loop_end.store(visible_end as f64);
            self.audio_state.loop_enabled.store(true, Ordering::Relaxed);

            let _ = self.command_tx.send(AudioCommand::SetLoopRegion(
                visible_start as f64,
                visible_end as f64,
            ));
            let _ = self.command_tx.send(AudioCommand::SetLoopEnabled(true));
        } else {
            // Use selected clips range
            let state = self.state.lock_sync();
            let mut min_beat: f64 = f64::MAX;
            let mut max_beat: f64 = 0.0;

            for &clip_id in &self.selected_clips {
                if let Some((track, loc)) = state.find_clip(clip_id) {
                    match loc {
                        crate::project::ClipLocation::Audio(idx) => {
                            if let Some(clip) = track.audio_clips.get(idx) {
                                min_beat = min_beat.min(clip.start_beat);
                                max_beat = max_beat.max(clip.start_beat + clip.length_beats);
                            }
                        }
                        crate::project::ClipLocation::Midi(idx) => {
                            if let Some(clip) = track.midi_clips.get(idx) {
                                min_beat = min_beat.min(clip.start_beat);
                                max_beat = max_beat.max(clip.start_beat + clip.length_beats);
                            }
                        }
                    }
                }
            }

            if min_beat < f64::MAX && max_beat > 0.0 {
                self.audio_state.loop_start.store(min_beat);
                self.audio_state.loop_end.store(max_beat);
                self.audio_state.loop_enabled.store(true, Ordering::Relaxed);

                let _ = self
                    .command_tx
                    .send(AudioCommand::SetLoopRegion(min_beat, max_beat));
                let _ = self.command_tx.send(AudioCommand::SetLoopEnabled(true));
            }
        }
    }

    // MIDI operations
    pub fn quantize_selected_notes(&mut self, strength: f32) {
        let grid = self.piano_roll_view.piano_roll.grid_snap;
        self.quantize_selected_notes_with_params(strength, grid, 0.0);
    }

    pub fn transpose_selected_notes(&mut self, semitones: i32) {
        self.push_undo();
        let Some(clip_id) = self.piano_roll_view.selected_clip else {
            return;
        };
        let note_ids = self.piano_roll_view.piano_roll.selected_note_ids.clone();
        if note_ids.is_empty() {
            return;
        }

        let _ = self.command_tx.send(AudioCommand::TransposeSelectedNotes {
            clip_id,
            note_ids,
            semitones,
        });
    }

    fn nudge_notes(&mut self, direction: f32, fine: bool, coarse: bool) {
        self.push_undo();
        let Some(clip_id) = self.piano_roll_view.selected_clip else {
            return;
        };
        let note_ids = self.piano_roll_view.piano_roll.selected_note_ids.clone();
        if note_ids.is_empty() {
            return;
        }

        let grid = self.piano_roll_view.piano_roll.grid_snap as f64;
        let delta_beats = if fine {
            (grid / 4.0).max(1e-6) * direction as f64
        } else if coarse {
            1.0 * direction as f64
        } else {
            grid * direction as f64
        };

        let _ = self.command_tx.send(AudioCommand::NudgeSelectedNotes {
            clip_id,
            note_ids,
            delta_beats,
        });
    }

    pub fn quantize_selected_notes_with_params(&mut self, strength: f32, grid: f32, _swing: f32) {
        self.push_undo();
        let Some(clip_id) = self.piano_roll_view.selected_clip else {
            return;
        };
        let note_ids = self.piano_roll_view.piano_roll.selected_note_ids.clone();
        if note_ids.is_empty() {
            return;
        }

        let _ = self.command_tx.send(AudioCommand::QuantizeSelectedNotes {
            clip_id,
            note_ids,
            strength,
            grid,
        });
    }

    pub fn humanize_selected_notes(&mut self, amount: f32) {
        self.push_undo();
        let Some(clip_id) = self.piano_roll_view.selected_clip else {
            return;
        };
        let note_ids = self.piano_roll_view.piano_roll.selected_note_ids.clone();
        if note_ids.is_empty() {
            return;
        }

        let _ = self.command_tx.send(AudioCommand::HumanizeSelectedNotes {
            clip_id,
            note_ids,
            amount,
        });
    }

    pub fn add_automation_lane(&mut self, track_id: u64, target: AutomationTarget) {
        self.push_undo();
        let _ = self
            .command_tx
            .send(AudioCommand::AddAutomationPoint(track_id, target, 0.0, 0.5));
    }

    pub fn zoom_to_fit(&mut self) {
        // Calculate the extent of all content
        let state = self.state.lock_sync();
        let mut max_beat: f64 = DEFAULT_MIN_PROJECT_BEATS; // Minimum 4 beats

        for track in state.tracks.values() {
            for clip in &track.audio_clips {
                max_beat = max_beat.max(clip.start_beat + clip.length_beats);
            }
        }

        // Calculate zoom level to fit content
        let available_width: f32 = 800.0;
        self.timeline_ui.zoom_x = (available_width / max_beat as f32).min(200.0).max(10.0);
        self.timeline_ui.scroll_x = 0.0;
    }

    pub fn reset_layout(&mut self) {
        // Reset all UI components to default positions
        self.timeline_ui = super::timeline::TimelineView::new();
        self.mixer_ui = super::mixer::MixerWindow::new();
        self.tracks_ui = super::tracks::TracksPanel::new();
    }

    pub fn tap_tempo(&mut self) {
        self.push_undo();
        let now = Instant::now();
        let taps = &mut self.touch_state.tap_times;

        // Keep only taps within the last 2 seconds
        taps.retain(|t| now.duration_since(*t).as_secs_f64() < 2.0);
        taps.push(now);

        if taps.len() >= 2 {
            let total: f64 = taps.windows(2).map(|w| (w[1] - w[0]).as_secs_f64()).sum();
            let avg = total / (taps.len() - 1) as f64;
            let bpm = (60.0 / avg) as f32;
            if (20.0..=999.0).contains(&bpm) {
                if let Some(transport) = &self.transport_ui.transport {
                    transport.set_bpm(bpm);
                } else {
                    self.audio_state.set_bpm(bpm);
                    let _ = self.command_tx.send(AudioCommand::SetBPM(bpm));
                }
            }
        }

        // cap stored taps so the Vec doesn't grow unbounded over time
        const MAX_TAPS: usize = 8;
        if taps.len() > MAX_TAPS {
            let drain = taps.len() - MAX_TAPS;
            taps.drain(0..drain);
        }
    }

    pub fn import_audio_dialog(&mut self) {
        self.dialogs.open_import_audio();
    }

    pub fn export_audio_dialog(&mut self) {
        self.dialogs.show_export_dialog();
    }

    pub fn is_selected_track_midi(&self) -> bool {
        let state = self.state.lock_sync();
        state
            .tracks
            .get(&self.selected_track)
            .map(|t| matches!(t.track_type, TrackType::Midi))
            .unwrap_or(false)
    }

    fn show_main_panels(&mut self, ui: &mut egui::Ui) {
        let show_midi = self.is_selected_track_midi();

        // Left panel - Tracks
        egui::Panel::left("tracks_panel")
            .default_size(300.0)
            .resizable(true)
            .show(ui, |ui| {
                let mut tracks_ui = std::mem::take(&mut self.tracks_ui);
                tracks_ui.show(ui, self);
                self.tracks_ui = tracks_ui;
            });

        // Central panel - Timeline or Piano Roll
        egui::CentralPanel::default_margins().show(ui, |ui| {
            if show_midi {
                // ui.heading("Piano Roll View");
                let mut piano_roll = std::mem::take(&mut self.piano_roll_view);
                piano_roll.show(ui, self);
                self.piano_roll_view = piano_roll;
            } else {
                let mut timeline = std::mem::take(&mut self.timeline_ui);
                timeline.show(ui, self);
                self.timeline_ui = timeline;
            }
        });
    }

    fn show_floating_windows(&mut self, ctx: &egui::Context) {
        // Mixer window
        if self.mixer_ui.is_visible() {
            let mut mixer = std::mem::take(&mut self.mixer_ui);
            mixer.show(ctx, self);
            self.mixer_ui = mixer;
        }

        // Dialogs
        let mut dialogs = std::mem::take(&mut self.dialogs);
        dialogs.show_all(ctx, self);
        self.dialogs = dialogs;

        // Performance monitor
        if self.show_performance {
            self.show_performance_window(ctx);
        }
    }

    fn process_ui_update(&mut self, update: UIUpdate) {
        match update {
            UIUpdate::Position(_pos) => {
                // NOTE: Read from AudioState directly now
            }
            UIUpdate::TrackLevels(levels) => {
                self.tracks_ui.update_levels(levels);
            }
            UIUpdate::GroupLevels(levels) => {
                self.tracks_ui.update_group_levels(levels);
            }
            UIUpdate::RecordingFinished(track_id, mut clip) => {
                self.push_undo();
                let mut state = self.state.lock_sync();
                clip.id = state.fresh_id();
                let clip_id = clip.id;

                let added = if let Some(track) = state.tracks.get_mut(&track_id) {
                    if !matches!(track.track_type, crate::model::track::TrackType::Midi) {
                        track.audio_clips.push(clip);
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };

                if added {
                    state.clips_by_id.insert(
                        clip_id,
                        crate::project::ClipRef {
                            track_id,
                            is_midi: false,
                        },
                    );
                }

                drop(state);
                let _ = self
                    .command_tx
                    .send(crate::messages::AudioCommand::UpdateTracks);
                self.project_manager.mark_dirty();
            }
            UIUpdate::RecordingFinishedRaw {
                track_id,
                samples,
                sample_rate,
                start_beat,
                length_beats,
            } => {
                self.push_undo();
                let mut state = self.state.lock_sync();
                let clip_id = state.fresh_id();
                let clip = crate::model::clip::AudioClip {
                    id: clip_id,
                    name: format!("Rec {}", chrono::Local::now().format("%H:%M:%S")),
                    start_beat,
                    length_beats,
                    samples,
                    sample_rate,
                    ..Default::default()
                };

                let added = if let Some(track) = state.tracks.get_mut(&track_id) {
                    if !matches!(track.track_type, crate::model::track::TrackType::Midi) {
                        track.audio_clips.push(clip);
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };

                if added {
                    state.clips_by_id.insert(
                        clip_id,
                        crate::project::ClipRef {
                            track_id,
                            is_midi: false,
                        },
                    );
                }

                drop(state);
                let _ = self
                    .command_tx
                    .send(crate::messages::AudioCommand::UpdateTracks);
                self.project_manager.mark_dirty();
            }
            UIUpdate::RecordingStateChanged(on) => {
                self.is_recording_ui = on;
            }
            UIUpdate::RecordingLevel(_) => {}
            UIUpdate::MasterLevel(_, _) => {}
            UIUpdate::PushUndo(snapshot) => {
                self.undo_stack.push_back(snapshot);
                self.redo_stack.clear();
                if self.undo_stack.len() > 100 {
                    self.undo_stack.remove(0);
                }
            }
            UIUpdate::PerformanceMetric {
                cpu_usage,
                buffer_fill,
                xruns,
                plugin_time_ms,
                latency_ms,
            } => {
                let metrics = crate::performance::PerformanceMetrics {
                    cpu_usage,
                    memory_usage: 0,
                    disk_streaming_rate: 0.0,
                    audio_buffer_health: buffer_fill,
                    plugin_processing_time: web_time::Duration::from_secs_f32(
                        plugin_time_ms / 1000.0,
                    ),
                    xruns: xruns as usize,
                    latency_ms,
                };
                self.performance_monitor.update_metrics(metrics);
                self.last_real_metrics_at = Some(web_time::Instant::now());
            }
            UIUpdate::NotesCutToClipboard(notes) => {
                self.note_clipboard = Some(notes);
            }
            UIUpdate::ExportStateUpdate(state) => {
                if let Some(dialog) = &mut self.dialogs.export_dialog {
                    dialog.set_state(state);
                }
            }
            UIUpdate::PluginParamsDiscovered {
                track_id,
                plugin_idx,
                plugin_id,
                has_editor,
                params,
            } => {
                let meta: Vec<PluginParamInfo> = params.iter().map(|p| p.clone()).collect();
                {
                    let mut state = self.state.lock_sync();
                    if let Some(track) = state.tracks.get_mut(&track_id) {
                        let resolved_idx = track
                            .plugin_chain
                            .iter()
                            .position(|p| p.id == plugin_id)
                            .or_else(|| {
                                if plugin_idx < track.plugin_chain.len() {
                                    Some(plugin_idx)
                                } else {
                                    None
                                }
                            });
                        if let Some(idx) = resolved_idx {
                            self.clap_param_meta.insert((track_id, idx), meta);
                            if let Some(plugin) = track.plugin_chain.get_mut(idx) {
                                plugin.params.clear();
                                plugin.has_editor = has_editor;
                                for param_info in &params {
                                    plugin
                                        .params
                                        .insert(param_info.name.clone(), param_info.current);
                                }
                            }
                            track.rebuild_plugin_index();
                        }
                    }
                }
            }
            UIUpdate::ReservedNoteIds { clip_id, note_ids } => {
                if self.piano_roll_view.selected_clip == Some(clip_id) {
                    self.piano_roll_view.piano_roll.selected_note_ids = note_ids;
                    self.piano_roll_view
                        .piano_roll
                        .temp_selected_indices
                        .clear();
                }
            }
            UIUpdate::TrackAdded(_) => {} // TODO: remove or migr. Which is better
            UIUpdate::TrackRemoved(_) => {}
            UIUpdate::TrackUpdated(_) => {}
            UIUpdate::ClipAdded(_) => {}
            UIUpdate::ClipRemoved(_) => {}
            UIUpdate::ClipUpdated(_) => {}
            UIUpdate::ClipsDuplicated(clip_ids) => {
                self.selected_clips = clip_ids;
            }
            UIUpdate::AutomationUpdated(_, _) => {}
            UIUpdate::PluginAdded(_, _) => {}
            UIUpdate::PluginRemoved(_, _) => {}
            UIUpdate::PluginUpdated(_, _) => {}
            UIUpdate::Error(_) => {}
            UIUpdate::Warning(_) => {}
            UIUpdate::Info(_) => {}
            #[cfg(target_arch = "wasm32")]
            UIUpdate::ImportedFileBlob {
                name,
                extension,
                bytes,
            } => {
                let bpm = self.audio_state.bpm.load();
                match extension.as_str() {
                    "mid" | "midi" => {
                        self.import_midi_blob_to_new_track(&name, &bytes);
                    }
                    "yadaw" | "ydw" => {
                        if let Ok(contents) = String::from_utf8(bytes.to_vec())
                            && let Ok(project) =
                                serde_json::from_str::<crate::project::Project>(&contents)
                        {
                            let live_bpm = self.audio_state.bpm.load();
                            let live_loop_start = self.audio_state.loop_start.load();
                            let live_loop_end = self.audio_state.loop_end.load();
                            let live_loop_enabled =
                                self.audio_state.loop_enabled.load(Ordering::Relaxed);

                            let mut state = self.state.lock_sync();
                            state.load_project(project);
                            state.bpm = live_bpm;
                            state.loop_start = live_loop_start;
                            state.loop_end = live_loop_end;
                            state.loop_enabled = live_loop_enabled;

                            crate::project::publish_project_settings(&state, &self.audio_state);

                            state.ensure_ids();
                            drop(state);

                            let _ = self.command_tx.send(AudioCommand::UpdateTracks);
                            let _ = self.command_tx.send(AudioCommand::RebuildAllRtChains);
                            self.hydrate_audio_cache();
                            self.dialogs
                                .show_success(&format!("Loaded project: {name}"));
                        }
                    }
                    "wav" | "flac" | "mp3" | "ogg" | "m4a" | "aac" => {
                        self.import_audio_blob_to_new_track(&name, &bytes, extension.as_str(), bpm);
                    }
                    _ => {}
                }
            }
        }
    }

    pub fn open_midi_clip_in_piano_roll(&mut self, clip_id: u64) {
        let track_id = {
            let state = self.state.lock_sync();
            state.clips_by_id.get(&clip_id).map(|r| r.track_id)
        };

        if let Some(tid) = track_id {
            self.select_track(tid);
            self.last_active_clip_per_track.insert(tid, clip_id);
        }

        self.piano_roll_view.set_editing_clip(clip_id);
    }

    fn show_performance_window(&mut self, ctx: &egui::Context) {
        egui::Window::new("Performance Monitor (TODO/WIP)")
            .open(&mut self.show_performance)
            .show(ctx, |ui| {
                if let Some(metrics) = self.performance_monitor.get_current_metrics() {
                    ui.label(format!("CPU Usage: {:.1}%", metrics.cpu_usage * 100.0));
                    ui.label(format!(
                        "Memory: {} MB",
                        metrics.memory_usage / (1024 * 1024)
                    ));
                    ui.label(format!("Latency: {:.1} ms", metrics.latency_ms));
                    ui.label(format!("XRuns: {}", metrics.xruns));

                    ui.separator();
                    ui.label("Optimization Hints:");

                    for hint in self.performance_monitor.get_optimization_hints() {
                        ui.horizontal(|ui| {
                            let color = match hint.severity {
                                crate::performance::Severity::Info => egui::Color32::LIGHT_BLUE,
                                crate::performance::Severity::Warning => egui::Color32::YELLOW,
                                crate::performance::Severity::Critical => egui::Color32::RED,
                            };
                            ui.colored_label(color, &hint.message);
                        });
                        ui.label(&hint.suggestion);
                    }
                }
            });
    }

    pub fn handle_action(&mut self, action: AppAction) {
        use AppAction::*;

        match action {
            PlayPause => {
                self.transport_ui.toggle_playback(&self.command_tx);
            }

            Stop => {
                if let Some(transport) = &self.transport_ui.transport {
                    transport.stop();
                }
            }

            Record => {
                if self.audio_state.recording.load(Ordering::Relaxed) {
                    let _ = self.command_tx.send(AudioCommand::StopRecording);
                } else {
                    let _ = self.command_tx.send(AudioCommand::StartRecording);
                }
            }

            GoToStart => {
                if let Some(transport) = &self.transport_ui.transport {
                    transport.set_position(0.0);
                }
            }

            Rewind => {
                if let Some(transport) = &self.transport_ui.transport {
                    transport.rewind_beats(4.0);
                }
            }

            FastForward => {
                if let Some(transport) = &self.transport_ui.transport {
                    transport.fast_forward(4.0);
                }
            }

            Undo => self.undo(),
            Redo => self.redo(),

            Copy => {
                if self.is_selected_track_midi() {
                    // Piano roll copy
                    let clipboard = self
                        .piano_roll_view
                        .copy_selected_notes(&self.state, self.selected_track);
                    if let Some(notes) = clipboard {
                        self.note_clipboard = Some(notes);
                    }
                } else {
                    // Timeline copy
                    self.copy_selected();
                }
            }

            Cut => {
                if self.is_selected_track_midi() {
                    self.push_undo();
                    self.piano_roll_view.cut_selected_notes(&self.command_tx);
                } else {
                    self.cut_selected();
                }
            }
            Paste => {
                if self.is_selected_track_midi() {
                    if let Some(ref clipboard) = self.note_clipboard.clone() {
                        self.push_undo();
                        self.piano_roll_view.paste_notes(
                            &self.audio_state,
                            &self.state,
                            &self.command_tx,
                            clipboard,
                        );
                    }
                } else {
                    self.paste_at_playhead();
                }
            }
            Delete => {
                if self.is_selected_track_midi() {
                    self.push_undo();
                    self.piano_roll_view.delete_selected_notes(&self.command_tx);
                } else {
                    self.delete_selected();
                }
            }

            SelectAll => {
                if self.is_selected_track_midi() {
                    self.piano_roll_view
                        .select_all_notes(&self.state, self.selected_track);
                } else {
                    self.select_all();
                }
            }

            DeselectAll => {
                if self.is_selected_track_midi() {
                    self.piano_roll_view.piano_roll.selected_note_ids.clear();
                    self.piano_roll_view
                        .piano_roll
                        .temp_selected_indices
                        .clear();
                } else {
                    self.deselect_all();
                }
            }

            Duplicate => {
                if self.is_selected_track_midi() {
                    self.push_undo();
                    self.piano_roll_view.duplicate_selected_notes_smart(
                        &self.state,
                        self.selected_track,
                        &self.command_tx,
                    );
                } else if self.selected_clips.is_empty() {
                    self.duplicate_selected_track();
                } else {
                    self.push_undo();
                    let selected_clips = self.selected_clips.clone();
                    let state = self.state.lock_sync();
                    for clip_id in selected_clips {
                        if let Some((_track, loc)) = state.find_clip(clip_id) {
                            match loc {
                                crate::project::ClipLocation::Midi(_) => {
                                    let _ = self
                                        .command_tx
                                        .send(AudioCommand::DuplicateMidiClip { clip_id });
                                }
                                crate::project::ClipLocation::Audio(_) => {
                                    let _ = self
                                        .command_tx
                                        .send(AudioCommand::DuplicateAudioClip { clip_id });
                                }
                            }
                        }
                    }
                }
            }

            NewProject => self.new_project(),
            OpenProject => self.dialogs.show_open_dialog(),
            SaveProject => self.save_project(),
            SaveProjectAs => self.dialogs.show_save_dialog(),
            ImportAudio => self.import_audio_dialog(),
            ExportAudio => self.export_audio_dialog(),
            ImportDawProject => self.import_dawproject_dialog(),
            ExportDawProject => self.export_dawproject_dialog(),

            ZoomIn => {
                if self.is_selected_track_midi() {
                    self.piano_roll_view.piano_roll.zoom_x =
                        (self.piano_roll_view.piano_roll.zoom_x * 1.25).min(500.0);
                } else {
                    self.timeline_ui.zoom_x = (self.timeline_ui.zoom_x * 1.25).min(500.0);
                }
            }

            ZoomOut => {
                if self.is_selected_track_midi() {
                    self.piano_roll_view.piano_roll.zoom_x =
                        (self.piano_roll_view.piano_roll.zoom_x * 0.8).max(10.0);
                } else {
                    self.timeline_ui.zoom_x = (self.timeline_ui.zoom_x * 0.8).max(10.0);
                }
            }

            ZoomToFit => self.zoom_to_fit(),
            ToggleMixer => self.mixer_ui.toggle_visibility(),
            TogglePianoRoll => self.switch_to_piano_roll(),
            ToggleTimeline => self.switch_to_timeline(),

            ToggleLoop => {
                self.push_undo();

                let enabled = !self.audio_state.loop_enabled.load(Ordering::Relaxed);
                self.audio_state
                    .loop_enabled
                    .store(enabled, Ordering::Relaxed);
                let _ = self.command_tx.send(AudioCommand::SetLoopEnabled(enabled));
            }

            SetLoopToSelection => self.set_loop_to_selection(),

            ClearLoop => {
                self.push_undo();

                self.audio_state
                    .loop_enabled
                    .store(false, Ordering::Relaxed);
                let _ = self.command_tx.send(AudioCommand::SetLoopEnabled(false));
            }

            NudgeLeft => self.nudge_notes(-1.0, false, false),
            NudgeRight => self.nudge_notes(1.0, false, false),
            NudgeLeftFine => self.nudge_notes(-1.0, true, false),
            NudgeRightFine => self.nudge_notes(1.0, true, false),
            NudgeLeftCoarse => self.nudge_notes(-1.0, false, true),
            NudgeRightCoarse => self.nudge_notes(1.0, false, true),

            TransposeUp => self.transpose_selected_notes(1),
            TransposeDown => self.transpose_selected_notes(-1),
            TransposeOctaveUp => self.transpose_selected_notes(12),
            TransposeOctaveDown => self.transpose_selected_notes(-12),

            VelocityUp => self.adjust_velocity(10),
            VelocityDown => self.adjust_velocity(-10),

            SplitAtPlayhead => self.split_selected_at_playhead(),
            Normalize => self.normalize_selected(),
            Reverse => self.reverse_selected(),
            FadeIn => self.apply_fade_in(),
            FadeOut => self.apply_fade_out(),

            QuantizeDialog => self.dialogs.show_quantize_dialog(),
            TransposeDialog => self.dialogs.show_transpose_dialog(),
            HumanizeDialog => self.dialogs.show_humanize_dialog(),

            GroupSelectedTracks => {
                if self.selected_tracks.len() < 2 {
                    self.dialogs.show_message(
                        "Select two or more tracks (Ctrl/Cmd-click or Shift-click) to group them.",
                    );
                } else {
                    self.create_group_from_selection();
                }
            }
            UngroupSelectedTracks => self.ungroup_selected_tracks(),
            UngroupAndDiscardGroup => {
                let groups: Vec<u64> = {
                    let state = self.state.lock_sync();
                    self.selected_tracks
                        .iter()
                        .filter_map(|tid| state.tracks.get(tid).and_then(|t| t.group_id))
                        .collect()
                };
                if groups.is_empty() {
                    self.dialogs.show_message("No selected track is in a group.");
                } else {
                    self.push_undo();
                    for gid in groups {
                        let _ = self.command_tx.send(AudioCommand::RemoveGroup(gid));
                    }
                }
            }
            SelectGroupMembers => {
                let group_id = self.selected_group.or_else(|| {
                    let state = self.state.lock_sync();
                    self.selected_tracks
                        .first()
                        .and_then(|tid| state.tracks.get(tid))
                        .and_then(|t| t.group_id)
                });
                match group_id {
                    Some(gid) => self.select_group_tracks(gid),
                    None => self.dialogs.show_message("No group selected."),
                }
            }
            ToggleGroupDialog => self.dialogs.show_track_grouping(),

            Escape => {
                // Close dialogs or deselect
                self.deselect_all();
                self.clear_track_selection();
                self.timeline_ui.show_clip_menu = false;
            }
        }
    }

    fn adjust_velocity(&mut self, delta: i8) {
        self.push_undo();

        let clip_id = match self.piano_roll_view.selected_clip {
            Some(id) => id,
            None => return,
        };

        let selected_ids = self.piano_roll_view.piano_roll.selected_note_ids.clone();
        if selected_ids.is_empty() {
            return;
        }

        let pattern_notes: Vec<MidiNote> = {
            let state = self.state.lock_sync();
            match state.find_clip(clip_id) {
                Some((track, ClipLocation::Midi(idx))) => {
                    let clip = &track.midi_clips[idx];
                    if let Some(pid) = clip.pattern_id {
                        state
                            .patterns
                            .get(&pid)
                            .map(|p| p.notes.clone())
                            .unwrap_or_else(|| clip.notes.clone())
                    } else {
                        clip.notes.clone()
                    }
                }
                _ => Vec::new(),
            }
        };

        if pattern_notes.is_empty() {
            return;
        }

        let mut updated: Vec<MidiNote> = Vec::new();
        for n in &pattern_notes {
            if selected_ids.contains(&n.id) {
                let mut nn = *n;
                let new_vel = (nn.velocity as i16 + delta as i16).clamp(1, 127) as u8;
                nn.velocity = new_vel;
                updated.push(nn);
            }
        }

        if updated.is_empty() {
            return;
        }

        let _ = self
            .command_tx
            .send(crate::messages::AudioCommand::UpdateNotesById {
                clip_id,
                notes: updated,
            });
    }

    pub fn switch_to_piano_roll(&mut self) {
        let midi_id = {
            let state = self.state.lock_sync();
            state
                .tracks
                .iter()
                .find(|(_id, t)| matches!(t.track_type, TrackType::Midi))
                .map(|(id, _track)| *id)
        };
        if let Some(id) = midi_id {
            self.select_track(id);
        } else {
            self.dialogs
                .show_message("No MIDI track found. Add a MIDI track first.");
        }
    }

    pub fn switch_to_timeline(&mut self) {
        let audio_id = {
            let state = self.state.lock_sync();
            state
                .track_order
                .iter()
                .find(|&&id| {
                    state
                        .tracks
                        .get(&id)
                        .map_or(false, |t| !matches!(t.track_type, TrackType::Midi))
                })
                .copied()
        };
        if let Some(id) = audio_id {
            self.select_track(id);
        } else {
            self.dialogs.show_message("No audio track found.");
        }
    }

    pub fn sync_views_after_model_change(&mut self) {
        let state = self.state.lock_sync();
        let tracks_len = state.tracks.len();
        if tracks_len == 0 {
            self.selected_track = 0;
            self.piano_roll_view.selected_clip = None;
            return;
        }

        // Refresh piano roll notes if a clip is selected
        if let Some(clip_id) = self.piano_roll_view.selected_clip {
            let _notes_opt = state
                .tracks
                .get(&self.selected_track)
                .and_then(|t| t.midi_clips.iter().find(|c| c.id == clip_id))
                .map(|c| c.notes.clone());
        }
    }

    fn focus_track(&mut self, track_id: u64) {
        self.selected_track = track_id;

        let is_midi = {
            let state = self.state.lock_sync();
            state
                .tracks
                .get(&track_id)
                .map_or(false, |t| matches!(t.track_type, TrackType::Midi))
        };

        if is_midi {
            if let Some(&last_clip_id) = self.last_active_clip_per_track.get(&track_id) {
                let state = self.state.lock_sync();
                if state.clips_by_id.contains_key(&last_clip_id) {
                    self.piano_roll_view.set_editing_clip(last_clip_id);
                    return;
                }
            }

            let current_pos = self.audio_state.get_position();
            let current_beat = {
                let state = self.state.lock_sync();
                state.position_to_beats(current_pos)
            };

            let state = self.state.lock_sync();
            let track = state.tracks.get(&track_id);

            let clip_under_playhead = track.and_then(|t| {
                t.midi_clips.iter().find(|c| {
                    current_beat >= c.start_beat && current_beat < (c.start_beat + c.length_beats)
                })
            });

            if let Some(clip) = clip_under_playhead {
                let id = clip.id;
                drop(state);
                self.piano_roll_view.set_editing_clip(id);
                self.last_active_clip_per_track.insert(track_id, id);
                return;
            }

            let first_clip = track.and_then(|t| t.midi_clips.first().map(|c| c.id));
            if let Some(id) = first_clip {
                drop(state);
                self.piano_roll_view.set_editing_clip(id);
                self.last_active_clip_per_track.insert(track_id, id);
            } else {
                drop(state);
                self.piano_roll_view.selected_clip = None;
            }
        }
    }

    pub fn select_track(&mut self, track_id: u64) {
        self.selected_tracks = vec![track_id];
        self.focus_track(track_id);
    }

    pub fn click_select_track(&mut self, track_id: u64, modifiers: egui::Modifiers) {
        if modifiers.shift {
            let anchor = self.selected_track;
            let range = {
                let state = self.state.lock_sync();
                let order = &state.track_order;
                match (
                    order.iter().position(|&id| id == anchor),
                    order.iter().position(|&id| id == track_id),
                ) {
                    (Some(a), Some(b)) => {
                        let (lo, hi) = (a.min(b), a.max(b));
                        order[lo..=hi].to_vec()
                    }
                    _ => vec![track_id],
                }
            };
            self.selected_tracks = range;
            self.focus_track(track_id);
        } else if modifiers.command || modifiers.ctrl {
            if let Some(pos) = self.selected_tracks.iter().position(|&id| id == track_id) {
                self.selected_tracks.remove(pos);
            } else {
                self.selected_tracks.push(track_id);
            }
            self.focus_track(track_id);
        } else {
            self.select_track(track_id);
        }
    }

    pub fn is_track_selected(&self, track_id: u64) -> bool {
        self.selected_tracks.contains(&track_id)
    }

    pub fn select_all_tracks(&mut self) {
        self.selected_tracks = {
            let state = self.state.lock_sync();
            state.track_order.clone()
        };
    }

    pub fn select_group(&mut self, group_id: u64) {
        self.selected_group = Some(group_id);
    }

    pub fn select_group_tracks(&mut self, group_id: u64) {
        let tracks = {
            let state = self.state.lock_sync();
            state.get_group_subtree_tracks(group_id)
        };
        if let Some(&last) = tracks.last() {
            self.selected_track = last;
        }
        self.selected_tracks = tracks;
        self.selected_group = Some(group_id);
    }

    pub fn create_group_from_selection(&mut self) {
        let tracks = self.selected_tracks.clone();
        self.create_group_named("New Group".to_string(), tracks, None);
    }

    pub fn create_group_named(
        &mut self,
        name: String,
        track_ids: Vec<u64>,
        parent_id: Option<u64>,
    ) {
        if track_ids.is_empty() && parent_id.is_none() {
            return;
        }
        self.push_undo();
        let _ = self.command_tx.send(AudioCommand::CreateGroup {
            name,
            track_ids,
            parent_id,
        });
    }

    pub fn ungroup_selected_tracks(&mut self) {
        let tracks = self.selected_tracks.clone();
        if tracks.is_empty() {
            return;
        }
        self.push_undo();
        for tid in tracks {
            let _ = self
                .command_tx
                .send(AudioCommand::RemoveTrackFromGroup(tid));
        }
    }

    pub fn get_selected_track(&self) -> Option<Track> {
        let state = self.state.lock_sync();
        state.tracks.get(&self.selected_track).cloned()
    }

    pub fn selected_track_display_index(&self) -> Option<usize> {
        let state = self.state.lock_sync();
        state
            .track_order
            .iter()
            .position(|&id| id == self.selected_track)
    }

    pub fn track_index_to_id(&self, idx: usize) -> Option<u64> {
        let state = self.state.lock_sync();
        state.track_order.get(idx).copied()
    }

    pub fn track_id_to_index(&self, track_id: u64) -> Option<usize> {
        let state = self.state.lock_sync();
        state.track_order.iter().position(|&id| id == track_id)
    }

    /// Get track by ID (old)
    pub fn get_track(&self, track_id: u64) -> Option<Track> {
        let state = self.state.lock_sync();
        state.tracks.get(&track_id).cloned()
    }

    pub fn invalidate_clap_params_for_track(&mut self, track_id: u64) {
        self.clap_param_meta.retain(|(tid, _), _| *tid != track_id);
    }

    /// Opens a file based on its extension, called when app is launched with a file argument
    pub fn open_file_from_path(&mut self, path: &Path) {
        let extension = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_lowercase());

        log::info!("Opening file from path: {:?} (ext: {:?})", path, extension);

        match extension.as_deref() {
            Some("mid") | Some("midi") => {
                self.import_midi_file_to_new_track(path);
            }
            Some("yadaw") => {
                self.load_project_from_path(path);
            }
            Some("dawproject") => match std::fs::read(path) {
                Ok(bytes) => self.import_dawproject_bytes(bytes),
                Err(e) => self
                    .dialogs
                    .show_error(&format!("Failed to read DAWproject file: {e}")),
            },
            Some("wav") | Some("flac") | Some("mp3") | Some("ogg") | Some("m4a") | Some("aac") => {
                self.import_audio_file_to_new_track(path);
            }
            _ => {
                log::warn!("Unknown file type: {:?}", path);
                self.dialogs.show_warning(&format!(
                    "Cannot open file: unknown type '{}'",
                    extension.unwrap_or_default()
                ));
            }
        }
    }

    /// Import a MIDI file, creating new MIDI tracks for each track in the file
    fn import_midi_file_to_new_track(&mut self, path: &Path) {
        let bpm = self.audio_state.bpm.load();
        match crate::midi_import::import_midi_file(path, bpm) {
            Ok(tracks) => {
                let name = path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                self.apply_imported_midi(tracks, name)
            }
            Err(e) => self.dialogs.show_error(&format!(
                "Failed to import MIDI file '{}': {}",
                path.display(),
                e
            )),
        }
    }

    /// Import MIDI from raw bytes.
    pub fn import_midi_blob_to_new_track(&mut self, name: &str, data: &[u8]) {
        let bpm = self.audio_state.bpm.load();
        match crate::midi_import::import_midi_data(data, bpm) {
            Ok(tracks) => self.apply_imported_midi(tracks, name.to_string()),
            Err(e) => self
                .dialogs
                .show_error(&format!("Failed to import MIDI '{name}': {e}")),
        }
    }

    fn apply_imported_midi(&mut self, imported_tracks: Vec<ImportedTrack>, source_label: String) {
        if imported_tracks.is_empty() {
            self.dialogs
                .show_message("No valid MIDI tracks found in file");
            return;
        }

        self.push_undo();
        let mut state = self.state.lock_sync();
        let mut first_new_track_id = None;

        let track_count = imported_tracks.len();
        for imported in imported_tracks {
            let track_id = state.fresh_id();
            let mut track = self
                .track_manager
                .create_track(UITrackType::Midi, Some(imported.name));

            track.midi_clips.clear();

            track.id = track_id;

            state.track_order.push(track_id);
            state.tracks.insert(track_id, track);

            if first_new_track_id.is_none() {
                first_new_track_id = Some(track_id);
            }

            let mut notes = imported.notes;
            if !notes.is_empty() {
                let clip_id = state.fresh_id();

                for note in &mut notes {
                    if note.id == 0 {
                        note.id = state.fresh_id();
                    }
                    if !note.duration.is_finite() || note.duration <= 0.0 {
                        note.duration = 1e-6;
                    }
                    if !note.start.is_finite() || note.start < 0.0 {
                        note.start = 0.0;
                    }
                }

                let length_beats = notes
                    .iter()
                    .map(|n| n.start + n.duration)
                    .fold(0.0f64, f64::max)
                    .max(0.000001);

                let pattern_id = state.fresh_id();
                let pattern = MidiPattern {
                    id: pattern_id,
                    notes: notes.clone(),
                };
                state.patterns.insert(pattern_id, pattern);

                let clip = MidiClip {
                    id: clip_id,
                    name: "Imported Clip".to_string(),
                    start_beat: 0.0,
                    length_beats,
                    notes: Vec::new(),
                    color: None,
                    velocity_offset: 0,
                    transpose: 0,
                    loop_enabled: false,
                    content_len_beats: length_beats,
                    pattern_id: Some(pattern_id),
                    quantize_grid: 0.25,
                    quantize_strength: 1.0,
                    quantize_enabled: false,
                    muted: false,
                    locked: false,
                    groove: None,
                    swing: 0.0,
                    humanize: 0.0,
                    content_offset_beats: 0.0,
                };

                if let Some(track) = state.tracks.get_mut(&track_id) {
                    track.midi_clips.push(clip);
                    state.clips_by_id.insert(
                        clip_id,
                        crate::project::ClipRef {
                            track_id,
                            is_midi: true,
                        },
                    );
                }
            }
        }

        state.ensure_ids();
        drop(state);

        if let Some(tid) = first_new_track_id {
            self.select_track(tid);
        }

        let _ = self.command_tx.send(AudioCommand::UpdateTracks);

        self.dialogs.show_success(&format!(
            "Imported {} track{} from {}",
            track_count,
            if track_count == 1 { "" } else { "s" },
            source_label,
        ));
    }

    /// creates a new audio track if needed
    fn import_audio_file_to_new_track(&mut self, path: &Path) {
        self.add_audio_track();
        let track_id = self.selected_track;

        let bpm = self.audio_state.bpm.load();
        match crate::audio_import::import_audio_file(path, bpm) {
            Ok(mut clip) => {
                self.push_undo();
                let mut state = self.state.lock_sync();
                clip.id = state.fresh_id();

                if let Some(track) = state.tracks.get_mut(&track_id) {
                    track.audio_clips.push(clip);
                    state.ensure_ids();
                }
                drop(state);

                let _ = self.command_tx.send(AudioCommand::UpdateTracks);
                self.cache_audio_after_import();
                self.dialogs.show_success(&format!(
                    "Imported audio file: {}",
                    path.file_name().unwrap_or_default().to_string_lossy()
                ));
            }
            Err(e) => {
                self.dialogs.show_error(&format!(
                    "Failed to import audio file '{}': {}",
                    path.display(),
                    e
                ));
            }
        }
    }

    /// Import audio from raw bytes (wasm file picker path).
    /// Import audio from raw bytes.
    pub fn import_audio_blob_to_new_track(
        &mut self,
        name: &str,
        data: &[u8],
        extension: &str,
        bpm: f32,
    ) {
        self.add_audio_track();
        let track_id = self.selected_track;

        let decode = || crate::audio_import::import_audio_data(name, data, extension, bpm);
        match decode() {
            Ok(mut clip) => {
                self.push_undo();
                let mut state = self.state.lock_sync();
                clip.id = state.fresh_id();

                if let Some(track) = state.tracks.get_mut(&track_id) {
                    track.audio_clips.push(clip);
                    state.ensure_ids();
                }
                drop(state);

                let _ = self.command_tx.send(AudioCommand::UpdateTracks);
                self.cache_audio_after_import();
                self.dialogs
                    .show_success(&format!("Imported audio: {name}"));
            }
            Err(e) => {
                self.dialogs
                    .show_error(&format!("Failed to import '{name}': {e}"));
            }
        }
    }

    /// On wasm, egui 0.36 only hands out the dropped file's name/path, not its
    /// bytes, so read them asynchronously and route the blob back through the
    /// UI queue where the import runs on the next frame.
    #[cfg(target_arch = "wasm32")]
    fn spawn_import_blob(
        &self,
        dropped: &egui::DroppedFileHandle,
        name: String,
        extension: String,
    ) {
        let ui_tx = self.ui_tx.clone();
        let dropped = dropped.clone();
        wasm_bindgen_futures::spawn_local(async move {
            match dropped.bytes_async().await {
                Ok(bytes) => {
                    let _ = ui_tx.send_sync(UIUpdate::ImportedFileBlob {
                        name,
                        extension,
                        bytes,
                    });
                }
                Err(e) => {
                    let _ = ui_tx
                        .send_sync(UIUpdate::Error(format!("Failed to read dropped file: {e}")));
                }
            }
        });
    }

    /// Spawn an async background task to persist decoded audio to the OPFS
    /// cache on wasm. No-op on native.
    fn cache_audio_after_import(&self) {
        #[cfg(target_arch = "wasm32")]
        {
            let entry = {
                let state = self.state.lock_sync();
                state
                    .tracks
                    .get(&self.selected_track)
                    .and_then(|t| t.audio_clips.last())
                    .and_then(|c| c.source_hash.map(|h| (h, c.samples.clone())))
            };
            if let Some((hash, samples)) = entry {
                crate::spawn_detached!(async move {
                    let _ = crate::wasm_persist::cache_audio_by_hash(hash, &samples).await;
                });
            }
        }
    }

    /// Iterate all clips with a `source_hash` and try to load their samples
    /// from the OPFS cache.
    pub fn hydrate_audio_cache(&self) {
        #[cfg(target_arch = "wasm32")]
        {
            let entries: Vec<(u64, usize, u64)> = {
                let state = self.state.lock_sync();
                state
                    .tracks
                    .iter()
                    .flat_map(|(&tid, t)| {
                        t.audio_clips
                            .iter()
                            .enumerate()
                            .filter_map(move |(i, c)| c.source_hash.map(|h| (tid, i, h)))
                    })
                    .collect()
            };
            let state_arc = self.state.clone();
            let command_tx = self.command_tx.clone();
            for (track_id, idx, hash) in entries {
                let state_arc = state_arc.clone();
                let command_tx = command_tx.clone();
                crate::spawn_detached!(async move {
                    let Some(cached) = crate::wasm_persist::read_cached_audio_by_hash(hash).await
                    else {
                        return;
                    };
                    let hydrated = {
                        let mut state = state_arc.lock_sync();
                        match state
                            .tracks
                            .get_mut(&track_id)
                            .and_then(|t| t.audio_clips.get_mut(idx))
                        {
                            Some(clip) if clip.source_hash == Some(hash) => {
                                clip.samples = Arc::new(cached);
                                true
                            }
                            _ => false,
                        }
                    };
                    if hydrated {
                        let _ = command_tx.send(AudioCommand::UpdateTracks);
                    }
                });
            }
        }
    }
}

#[cfg(target_os = "android")]
impl YadawApp {
    fn open_pending_shared_files(&mut self) {
        for path in crate::android_saf::take_pending_shared_files() {
            self.open_file_from_path(&path);
        }
    }
}

impl eframe::App for YadawApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        #[cfg(target_os = "android")]
        {
            let _ = crate::android_saf::EGUI_CTX.set(ctx.clone());
            self.open_pending_shared_files();
        }

        if ctx.input(|i| i.viewport().close_requested()) {
            if self.project_manager.is_dirty() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.show_close_confirmation = true;
            }
        }

        if self.show_close_confirmation {
            egui::Modal::new(egui::Id::new("close_confirm_modal")).show(&ctx, |ui| {
                ui.set_width(300.0);
                ui.heading("Unsaved Changes");
                ui.label("You have unsaved changes. Do you want to save before closing?");

                ui.separator();

                ui.horizontal(|ui| {
                    if ui.button("Save").clicked() {
                        self.save_project();
                        if !self.project_manager.is_dirty() {
                            self.show_close_confirmation = false;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                    }

                    if ui.button("Don't Save").clicked() {
                        self.show_close_confirmation = false;
                        self.project_manager.mark_clean();

                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }

                    if ui.button("Cancel").clicked() {
                        self.show_close_confirmation = false;
                    }
                });
            });
        }

        self.theme_manager.apply_theme(&ctx);

        while let Ok(update) = self.ui_rx.try_recv() {
            self.process_ui_update(update);
        }

        if self.is_selected_track_midi() {
            self.input_manager.set_context(ActionContext::PianoRoll);
        } else {
            self.input_manager.set_context(ActionContext::Timeline);
        }

        let actions = self.input_manager.poll_actions(&ctx);

        for action in actions {
            self.handle_action(action);
        }

        {
            let dropped_files: Vec<egui::DroppedFileHandle> =
                ctx.input(|i| i.raw.dropped_files.clone());
            for dropped in &dropped_files {
                #[cfg(target_arch = "wasm32")]
                let name = dropped
                    .path()
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("dropped")
                    .to_string();
                let extension = dropped
                    .path()
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|s| s.to_lowercase());

                match extension.as_deref() {
                    Some("mid") | Some("midi") => {
                        #[cfg(not(target_arch = "wasm32"))]
                        self.import_midi_file_to_new_track(dropped.path());
                        #[cfg(target_arch = "wasm32")]
                        self.spawn_import_blob(dropped, name, "mid".to_string());
                    }
                    Some("yadaw") | Some("ydw") => {
                        #[cfg(not(target_arch = "wasm32"))]
                        match std::env::current_exe() {
                            Ok(exe) => {
                                match std::process::Command::new(&exe).arg(dropped.path()).spawn() {
                                    Ok(_) => {
                                        log::info!(
                                            "Launched new YADAW instance for project: {:?}",
                                            dropped.path()
                                        );
                                    }
                                    Err(e) => {
                                        log::error!("Failed to launch new YADAW instance: {}", e);
                                        self.dialogs.show_error(&format!(
                                            "Failed to open project in new window: {}",
                                            e
                                        ));
                                    }
                                }
                            }
                            Err(e) => {
                                log::error!("Failed to get current executable path: {}", e);
                            }
                        }
                        #[cfg(target_arch = "wasm32")]
                        self.spawn_import_blob(
                            dropped,
                            name,
                            extension.clone().unwrap_or_default(),
                        );
                    }
                    Some("wav") | Some("flac") | Some("mp3") | Some("ogg") | Some("m4a")
                    | Some("aac") => {
                        #[cfg(not(target_arch = "wasm32"))]
                        self.import_audio_file_to_new_track(dropped.path());
                        #[cfg(target_arch = "wasm32")]
                        self.spawn_import_blob(
                            dropped,
                            name,
                            extension.clone().unwrap_or_default(),
                        );
                    }
                    _ => {
                        #[cfg(not(target_arch = "wasm32"))]
                        self.dialogs.show_warning(&format!(
                            "Cannot open dropped file: unknown type '{}'",
                            extension.unwrap_or_default()
                        ));
                    }
                }
            }
        }

        let mut menu_bar = std::mem::take(&mut self.menu_bar);
        menu_bar.show(ui, self);
        self.menu_bar = menu_bar;

        let mut transport_ui = std::mem::take(&mut self.transport_ui);
        transport_ui.show(ui, self);
        self.transport_ui = transport_ui;

        self.show_main_panels(ui);

        self.show_floating_windows(&ctx);

        if self.audio_state.playing.load(Ordering::Relaxed) {
            ctx.request_repaint();
        }

        if self.project_manager.get_current_project().is_some()
            && self.last_autosave.elapsed() > self.autosave_interval
        {
            let state_guard = self.state.lock_sync();
            if let Err(e) = self.project_manager.auto_save(&state_guard) {
                log::error!("Auto-save failed: {}", e);
            }
            self.last_autosave = Instant::now();
        }
    }
}

impl Drop for YadawApp {
    fn drop(&mut self) {
        let _ = self.input_manager.save_shortcuts(&shortcuts_path());
        let _ = self.theme_manager.save_custom_themes(&custom_themes_path());
        let _ = self.theme_manager.save_current_theme(&current_theme_path());
    }
}
