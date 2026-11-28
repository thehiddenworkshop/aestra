use aestra_authoring::{
    CommandError, CommandExecutor, CommandHistory, EffectCommand, EffectDiff, EffectTransaction,
    LockState, MaterialAuthoringDocument, MaterialCommand, MaterialCommandExecutor,
    MaterialTransaction, Selection, TransactionPreview,
};
use aestra_compiler::{CompileError, EffectCompiler};
use aestra_core::material::{MaterialParameterValue, MaterialProgram};
use aestra_core::{
    AssetError, AssetId, AssetKind, BlendMode, ColorKey, CurveKey, EffectAsset, EffectClipId,
    EffectParameter, EffectPlaybackMode, Emitter, EmitterId, EmitterRegion, EmitterRegionId,
    EmitterTransform, EventId, EventLink, EventTrigger, FlipbookDefinition, FlipbookPlaybackMode,
    FlipbookTimeSource, MaterialDefinition, MaterialId, MaterialInput, MaterialProperties,
    ModuleId, ModuleInstance, RendererId, RendererInstance, RendererProperties, ValidationReport,
    Value,
};
use aestra_runtime::{
    CheckpointBackendId, CheckpointContext, CheckpointPolicy, CompiledEffect, EffectInstance,
    PlaybackClock, PlaybackDriver, SeekOrigin, SeekPlan, SimulationSeekMode,
};
use bevy::prelude::Resource;
use std::{
    collections::BTreeMap,
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};
#[cfg(test)]
use thiserror::Error;

#[cfg(test)]
#[derive(Debug, Error)]
pub(crate) enum SessionError {
    #[error(transparent)]
    Asset(#[from] AssetError),
    #[error(transparent)]
    Compile(#[from] CompileError),
}

pub(crate) struct PendingChange {
    pub preview: TransactionPreview,
    pub diagnostics: ValidationReport,
    pub can_apply: bool,
}

#[derive(Clone, Default)]
struct PreviewLoop {
    frames: Option<Range<u64>>,
    enabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EventLinkError {
    SameEmitter,
    Duplicate,
    TargetMissing,
}

#[derive(Resource)]
pub(crate) struct EditorSession {
    pub(crate) material_target: crate::material_document::MaterialEditingTarget,
    pub(crate) material_history_active: bool,
    pub effect: EffectAsset,
    pub source_path: Option<PathBuf>,
    pub selection: Selection,
    pub selected_emitter_region: Option<EmitterRegionId>,
    pub locks: LockState,
    pub diagnostics: ValidationReport,
    pub last_diff: EffectDiff,
    pub pending_change: Option<PendingChange>,
    interaction_source: Option<EffectAsset>,
    /// Shared playhead clock + simulated instance + backward-scrub checkpoint cache
    /// (client-runtime unification, M-CR2). The editor keeps its own seek/advance
    /// orchestration and delegates the identical leaf primitives to the driver.
    pub(crate) driver: PlaybackDriver,
    /// False while the last preview compile failed: the driver still holds the previous
    /// instance, but it must not be presented or evaluated. `preview()` gates on this.
    preview_valid: bool,
    pub preview_seed: u64,
    pub solo_emitter: Option<EmitterId>,
    pub playing: bool,
    preview_loop: PreviewLoop,
    pub speed: f32,
    pub dirty: bool,
    pub(crate) material_drafts: crate::material_drafts::MaterialDrafts,
    pub status: String,
    pub samples: Vec<aestra_runtime::ParticleSample>,
    pub ui_revision: u64,
    history: CommandHistory,
    pub(crate) operation_order: crate::history::asset_order::EditOrder,
    history_generation: u64,
    saved_effect: Option<EffectAsset>,
    /// An untouched scratch starter is not user-authored work to discard.
    unsaved_starter: Option<EffectAsset>,
    saved_source_bytes: Option<Vec<u8>>,
    effect_revision: u64,
    last_seek: SeekPlan,
    /// Editor-only stand-ins for the effect's host objects in the preview (host bindings HB11c).
    /// Never saved, never part of history.
    pub(crate) preview_mocks:
        std::collections::BTreeMap<aestra_core::BindingId, crate::preview_mocks::PreviewMock>,
    /// Children each event link could not spawn in the preview so far, from the GPU's readback
    /// (event system E0). Links that lost none are absent. Never saved.
    pub(crate) event_link_drops: std::collections::BTreeMap<EventId, u64>,
    /// Input events sent to the preview from the Interface section (event system E2), replayed by
    /// every seek. Never saved, never part of history.
    pub(crate) preview_inputs: Vec<aestra_runtime::HostInputEvent>,
    /// The latest outputs the preview raised (event system E2b), newest last, and a count of all
    /// heard so far so views refresh in place. Never saved.
    pub(crate) preview_outputs: std::collections::VecDeque<aestra_runtime::EffectOutputEvent>,
    pub(crate) preview_outputs_heard: u64,
}

impl EditorSession {
    /// Detached document state for explicit I/O, without particle buffers/checkpoints.
    /// Keep command history so successful extraction remains undoable; ordinary save
    /// completions only merge persistence fields into the live session.
    pub(crate) fn fork_for_io(&self) -> Self {
        Self {
            material_target: self.material_target.clone(),
            material_history_active: self.material_history_active,
            effect: self.effect.clone(),
            source_path: self.source_path.clone(),
            selection: self.selection,
            selected_emitter_region: self.selected_emitter_region,
            locks: self.locks.clone(),
            diagnostics: self.diagnostics.clone(),
            last_diff: self.last_diff.clone(),
            pending_change: None,
            interaction_source: None,
            // Detached for I/O: keep the playhead, drop particle history and checkpoints.
            driver: {
                let mut driver = new_playback_driver(self.driver.instance.clone());
                driver.clock = self.driver.clock;
                driver
            },
            preview_valid: false,
            preview_seed: self.preview_seed,
            solo_emitter: self.solo_emitter,
            playing: self.playing,
            preview_loop: self.preview_loop.clone(),
            speed: self.speed,
            dirty: self.dirty,
            material_drafts: self.material_drafts.clone(),
            status: self.status.clone(),
            samples: Vec::new(),
            ui_revision: self.ui_revision,
            history: self.history.clone(),
            operation_order: self.operation_order.clone(),
            history_generation: self.history_generation,
            saved_effect: self.saved_effect.clone(),
            unsaved_starter: self.unsaved_starter.clone(),
            saved_source_bytes: self.saved_source_bytes.clone(),
            effect_revision: self.effect_revision,
            last_seek: self.last_seek,
            preview_mocks: self.preview_mocks.clone(),
            event_link_drops: self.event_link_drops.clone(),
            preview_inputs: self.preview_inputs.clone(),
            preview_outputs: self.preview_outputs.clone(),
            preview_outputs_heard: self.preview_outputs_heard,
        }
    }

    /// A save may finish after more edits: accept only the saved baseline, never the worker's
    /// authored effect/history/playhead. Newer edits remain dirty and undoable.
    pub(crate) fn accept_io_save(&mut self, saved: &Self) {
        self.source_path.clone_from(&saved.source_path);
        self.saved_effect.clone_from(&saved.saved_effect);
        self.saved_source_bytes
            .clone_from(&saved.saved_source_bytes);
        self.status.clone_from(&saved.status);
        self.update_dirty_state();
        self.ui_revision += 1;
    }
    #[cfg(test)]
    pub fn from_embedded_sample(source: &str) -> Self {
        let effect = EffectAsset::from_ron(source)
            .expect("the bundled Prism Bloom sample must always be valid");
        Self::from_effect(
            effect,
            None,
            "Previewing embedded Prism Bloom — use Save As to create a document".into(),
        )
    }

    pub(crate) fn for_unopened_project() -> Self {
        let mut session = Self::from_effect(blank_effect(), None, "Choose a project".into());
        session.unsaved_starter = Some(session.effect.clone());
        session.saved_effect = None;
        session.dirty = true;
        session.playing = false;
        session
    }

    fn from_effect(effect: EffectAsset, source_path: Option<PathBuf>, status: String) -> Self {
        let selection = Selection::for_effect(&effect);
        let diagnostics = effect.validation_report();
        let preview_seed = 0;
        let preview = compile_preview(&effect, preview_seed).expect("the effect must compile");
        let saved_effect = effect.clone();
        Self {
            material_target: Default::default(),
            material_history_active: false,
            effect,
            source_path,
            selection,
            selected_emitter_region: None,
            locks: LockState::default(),
            diagnostics,
            last_diff: EffectDiff::default(),
            pending_change: None,
            interaction_source: None,
            driver: new_playback_driver(preview),
            preview_valid: true,
            preview_seed,
            solo_emitter: None,
            playing: true,
            preview_loop: PreviewLoop::default(),
            speed: 1.0,
            dirty: false,
            material_drafts: Default::default(),
            status,
            samples: Vec::with_capacity(384),
            ui_revision: 0,
            history: CommandHistory::default(),
            operation_order: Default::default(),
            history_generation: 0,
            saved_effect: Some(saved_effect),
            unsaved_starter: None,
            saved_source_bytes: None,
            effect_revision: 0,
            last_seek: direct_seek_plan(0),
            preview_mocks: Default::default(),
            event_link_drops: Default::default(),
            preview_inputs: Vec::new(),
            preview_outputs: Default::default(),
            preview_outputs_heard: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn from_test_effect(effect: EffectAsset) -> Self {
        effect
            .validate()
            .expect("deterministic editor test effect must be valid");
        Self::from_effect(
            effect,
            Some(PathBuf::from("fixtures/editor-test-effect.aestra.ron")),
            "Previewing deterministic editor test effect".into(),
        )
    }

    /// The compiled preview instance, or `None` while the last compile failed.
    pub fn preview(&self) -> Option<&EffectInstance> {
        if self.preview_valid {
            Some(&self.driver.instance)
        } else {
            None
        }
    }

    /// Mutable access to the compiled preview instance, or `None` while the last compile failed.
    pub fn preview_mut(&mut self) -> Option<&mut EffectInstance> {
        if self.preview_valid {
            Some(&mut self.driver.instance)
        } else {
            None
        }
    }

    /// Installs a freshly compiled preview instance and marks it presentable.
    fn set_preview(&mut self, instance: EffectInstance) {
        self.driver.instance = instance;
        self.preview_valid = true;
    }

    fn set_edited_preview(&mut self, mut instance: EffectInstance) {
        let time = self.simulation_time();
        if instance.time() != time {
            instance.set_playback_time(time);
        }
        self.set_preview(instance);
    }

    /// Installs a compiled preview when `Some`, or marks the current instance stale when `None`.
    /// The stale instance is retained (the driver owns one) but hidden behind [`Self::preview`].
    fn set_preview_opt(&mut self, instance: Option<EffectInstance>) {
        match instance {
            Some(instance) => self.set_preview(instance),
            None => self.preview_valid = false,
        }
    }

    /// Restarts the playhead and the preview instance to frame zero, preserving the seed.
    fn restart_playhead(&mut self) {
        self.driver.clock.restart();
        self.driver.instance.restart();
        self.driver.instance.set_seed(self.preview_seed);
    }

    pub fn restart(&mut self) {
        self.reset_transport_position();
        self.playing = true;
        self.status = "Choreography restarted".into();
    }

    pub fn stop(&mut self) {
        self.reset_transport_position();
        self.playing = false;
        self.status = "Choreography stopped".into();
    }

    fn reset_transport_position(&mut self) {
        if self.preview_loop.enabled
            && let Some(frames) = self.preview_loop_frames()
            && frames.start != 0
        {
            self.restore_preview_frame(frames.start);
            return;
        }
        self.restart_playhead();
        self.last_seek = SeekPlan {
            target_frame: 0,
            origin: SeekOrigin::Restart,
            replay_ticks: 0,
        };
    }

    pub fn time(&self) -> f32 {
        self.driver.clock.time(self.playback_duration())
    }

    pub fn simulation_time(&self) -> f32 {
        if self.playback_mode().is_continuous() {
            self.driver.clock.elapsed_time()
        } else {
            self.time()
        }
    }

    pub fn frame(&self) -> u64 {
        self.driver.clock.frame()
    }

    /// The playback tick rate. Accessor so external code does not reach into the
    /// clock representation (now owned by the shared [`PlaybackDriver`], M-CR2).
    pub fn tick_rate(&self) -> u32 {
        self.driver.tick_rate()
    }

    pub fn playback_duration(&self) -> f32 {
        self.pending_change
            .as_ref()
            .filter(|pending| pending.can_apply)
            .map_or(self.effect.duration, |pending| {
                pending.preview.candidate().duration
            })
    }

    fn preview_loop_frames(&self) -> Option<Range<u64>> {
        let mut frames = self.preview_loop.frames.clone()?;
        frames.end = frames
            .end
            .min(self.driver.clock.maximum_frame(self.playback_duration()));
        (!frames.is_empty()).then_some(frames)
    }

    pub fn preview_loop_range(&self) -> Option<Range<f32>> {
        let frames = self.preview_loop_frames()?;
        let duration = self.playback_duration();
        Some(
            self.driver.clock.time_for_frame(frames.start, duration)
                ..self.driver.clock.time_for_frame(frames.end, duration),
        )
    }

    pub fn preview_loop_active(&self) -> bool {
        self.preview_loop.enabled && self.preview_loop_frames().is_some()
    }

    pub fn jump_across_preview_loop_seam(&mut self) -> Option<u64> {
        let range = self.preview_loop_frames()?;
        let last = range.end - 1;
        let target = if self.frame() == last {
            range.start
        } else {
            last
        };
        self.playing = false;
        self.restore_preview_frame(target);
        Some(target)
    }

    pub fn set_preview_loop_boundary(&mut self, start: bool) -> bool {
        let maximum = self.driver.clock.maximum_frame(self.playback_duration());
        let mut frames = self.preview_loop_frames().unwrap_or(0..maximum);
        if start {
            frames.start = self.frame().min(maximum);
        } else {
            frames.end = self.frame().min(maximum);
        }
        if frames.is_empty() {
            return false;
        }
        self.preview_loop.frames = Some(frames);
        self.ui_revision += 1;
        true
    }

    pub fn toggle_preview_loop(&mut self) {
        if self.preview_loop_active() {
            self.preview_loop.enabled = false;
        } else {
            let maximum = self.driver.clock.maximum_frame(self.playback_duration());
            if maximum == 0 {
                return;
            }
            if self.preview_loop_frames().is_none() {
                self.preview_loop.frames = Some(0..maximum);
            }
            self.preview_loop.enabled = true;
        }
        self.ui_revision += 1;
    }

    pub fn clear_preview_loop(&mut self) {
        if self.preview_loop.frames.is_some() {
            self.preview_loop = PreviewLoop::default();
            self.ui_revision += 1;
        }
    }

    fn playback_mode(&self) -> EffectPlaybackMode {
        self.pending_change
            .as_ref()
            .filter(|pending| pending.can_apply)
            .map_or(self.effect.playback_mode, |pending| {
                pending.preview.candidate().playback_mode
            })
    }

    pub fn seek_mode(&self) -> SimulationSeekMode {
        self.preview()
            .map_or(SimulationSeekMode::RestartReplay, |preview| {
                preview.effect().seek_mode
            })
    }

    pub fn seek_status(&self) -> String {
        if self.preview().is_some_and(|preview| {
            preview
                .effect()
                .emitters
                .iter()
                .filter(|emitter| emitter.enabled)
                .any(|emitter| {
                    emitter.renderers.iter().any(|renderer| {
                        matches!(
                            renderer.kind,
                            aestra_runtime::RendererPlanKind::Trail { .. }
                        )
                    })
                })
        }) {
            return "DIRECT SEEK · GPU TRAIL REPLAY".into();
        }
        match self.seek_mode() {
            SimulationSeekMode::StatelessDirect => "DIRECT SEEK · STATELESS".into(),
            SimulationSeekMode::CheckpointRestore => {
                let (count, bytes) = self
                    .driver
                    .checkpoints()
                    .map_or((0, 0), |store| (store.len(), store.estimated_bytes()));
                format!(
                    "{} CHECKPOINTS · {} KB · {}",
                    count,
                    bytes.div_ceil(1024),
                    seek_origin_label(self.last_seek.origin)
                )
            }
            SimulationSeekMode::RestartReplay => format!(
                "RESTART + REPLAY FALLBACK · {}",
                seek_origin_label(self.last_seek.origin)
            ),
        }
    }

    pub fn seek_time(&mut self, time: f32) {
        let duration = self.playback_duration();
        let mut target = self.driver.clock;
        target.seek_seconds(time, duration);
        self.seek_frame(target.frame());
    }

    pub fn step_frame(&mut self, direction: i8) {
        let target = if direction < 0 {
            self.frame().saturating_sub(1)
        } else {
            self.frame().saturating_add(1)
        };
        self.seek_frame(target);
    }

    pub fn toggle_preview_solo(&mut self, emitter: EmitterId) -> bool {
        if !self.effect.emitters.iter().any(|item| item.id == emitter) {
            return false;
        }
        self.solo_emitter = (self.solo_emitter != Some(emitter)).then_some(emitter);
        self.driver.clear_checkpoints();
        self.driver.clock.restart();
        self.refresh_preview();
        self.status = if self.solo_emitter.is_some() {
            "Soloing emitter in preview".into()
        } else {
            "Emitter solo cleared".into()
        };
        self.ui_revision += 1;
        true
    }

    pub fn advance_playback(&mut self, delta_seconds: f32) {
        if !self.playing {
            return;
        }
        let duration = self.playback_duration();
        let previous_clock = self.driver.clock;
        if self.preview_loop.enabled
            && let Some(range) = self.preview_loop_frames()
        {
            let mut clock = previous_clock;
            if clock.advance_in_loop(delta_seconds, self.speed, range) {
                // A whole number of cycles can land on the same pose. Keep
                // that reconstruction in flight, particularly for one-frame loops.
                if clock.frame() != previous_clock.frame()
                    || clock.elapsed_time() != previous_clock.elapsed_time()
                {
                    self.restore_preview_frame(clock.frame());
                }
            } else {
                self.advance_preview_ticks(
                    previous_clock,
                    clock.frame() - previous_clock.frame(),
                    duration,
                    false,
                );
            }
            self.driver.clock = clock;
            return;
        }
        let looping = self.playback_mode().is_looping();
        let result = self
            .driver
            .clock
            .advance(delta_seconds, self.speed, duration, looping);
        let ticks = if looping {
            result.ticks
        } else {
            self.frame().saturating_sub(previous_clock.frame())
        };
        self.advance_preview_ticks(previous_clock, ticks, duration, looping);
        if result.reached_end {
            self.playing = false;
        }
    }

    fn advance_preview_ticks(
        &mut self,
        mut tick_clock: PlaybackClock,
        ticks: u64,
        duration: f32,
        looping: bool,
    ) {
        // Live playback intentionally advances the instance without recording checkpoints;
        // the editor only checkpoints during scrub-replay. (Seek/scrub delegates to the
        // driver; this advance loop stays host-specific — M-CR2.)
        if self.seek_mode() != SimulationSeekMode::StatelessDirect && self.preview_valid {
            for _ in 0..ticks {
                let previous_tick = tick_clock;
                tick_clock.advance_ticks(1, duration, looping);
                self.driver
                    .instance
                    .advance_clock(previous_tick, tick_clock);
            }
        }
    }

    #[cfg(test)]
    pub fn evaluate_preview(&mut self, output: &mut Vec<aestra_runtime::ParticleSample>) {
        let time = self.simulation_time();
        let mode = self.seek_mode();
        let Some(preview) = self.preview_mut() else {
            output.clear();
            return;
        };
        if mode == SimulationSeekMode::StatelessDirect {
            preview.set_playback_time(time);
        }
        preview.evaluate(output);
        self.record_checkpoint_if_due();
    }

    /// Scrubs to a frame using the editor's discontinuity policy. The plan/restore/replay
    /// primitives are shared with the runtime via the driver's checkpoint cache; the arm
    /// dispatch (and its epoch handling) stays here so the editor keeps its exact scrub feel.
    fn seek_frame(&mut self, target_frame: u64) {
        let duration = self.playback_duration();
        let target_frame = target_frame.min(self.driver.clock.maximum_frame(duration));
        let context = self.checkpoint_context();
        let mode = self.seek_mode();
        let current_frame = self.driver.clock.frame();
        let store = self
            .driver
            .checkpoints()
            .expect("the editor keeps the scrub checkpoint cache enabled");
        let plan = store.plan_seek(mode, &context, current_frame, target_frame);
        let restored = match plan.origin {
            SeekOrigin::Checkpoint { frame } => store
                .nearest_at_or_before(&context, frame)
                .map(|checkpoint| checkpoint.state.clone()),
            _ => None,
        };

        match plan.origin {
            SeekOrigin::Direct => {
                self.driver.clock.seek_frame(target_frame, duration);
                let time = self.time();
                if let Some(preview) = self.preview_mut() {
                    preview.seek(time);
                }
            }
            SeekOrigin::Current => self.replay_ticks(plan.replay_ticks),
            SeekOrigin::Checkpoint { frame } => {
                if let Some(preview) = restored {
                    self.set_preview(preview);
                    self.driver.clock.seek_frame(frame, duration);
                    self.replay_ticks(plan.replay_ticks);
                } else {
                    self.restart_for_replay();
                    self.replay_ticks(target_frame);
                }
            }
            SeekOrigin::Restart => {
                self.restart_for_replay();
                self.replay_ticks(plan.replay_ticks);
            }
        }
        self.last_seek = plan;
        self.playing = false;
        self.status = format!(
            "Scrubbed to frame {} ({:.3}s) via {}",
            self.frame(),
            self.time(),
            seek_origin_label(plan.origin)
        );
    }

    /// Steps the playhead forward `ticks`, replaying the simulation and recording checkpoints.
    /// Delegates to the shared driver when a valid preview exists; otherwise steps the clock
    /// only, matching the previous behavior when the preview failed to compile.
    fn replay_ticks(&mut self, ticks: u64) {
        let duration = self.playback_duration();
        if self.preview_valid {
            let mode = self.seek_mode();
            let context = self.checkpoint_context();
            self.driver.replay_ticks(ticks, duration, mode, &context);
        } else {
            for _ in 0..ticks {
                self.driver.clock.step_forward(duration);
            }
        }
    }

    fn restart_for_replay(&mut self) {
        self.restart_playhead();
    }

    fn restore_preview_frame(&mut self, frame: u64) {
        let duration = self.playback_duration();
        let frame = frame.min(self.driver.clock.maximum_frame(duration));
        match self.seek_mode() {
            SimulationSeekMode::StatelessDirect => {
                self.driver.clock.seek_frame(frame, duration);
                let time = self.time();
                if let Some(preview) = self.preview_mut() {
                    preview.seek(time);
                }
                self.last_seek = direct_seek_plan(frame);
            }
            SimulationSeekMode::CheckpointRestore | SimulationSeekMode::RestartReplay => {
                self.restart_for_replay();
                self.replay_ticks(frame);
                self.last_seek = SeekPlan {
                    target_frame: frame,
                    origin: SeekOrigin::Restart,
                    replay_ticks: frame,
                };
            }
        }
    }

    /// Records a scrub checkpoint at the current frame when due. Playback replay records
    /// through the driver directly; this helper only backs the test-only `evaluate_preview`.
    #[cfg(test)]
    fn record_checkpoint_if_due(&mut self) {
        if !self.preview_valid {
            return;
        }
        let mode = self.seek_mode();
        let context = self.checkpoint_context();
        let frame = self.driver.clock.frame();
        self.driver.record_checkpoint(mode, &context, frame);
    }

    fn checkpoint_context(&self) -> CheckpointContext {
        let effect = self
            .pending_change
            .as_ref()
            .filter(|pending| pending.can_apply)
            .map_or(self.effect.id, |pending| pending.preview.candidate().id);
        CheckpointContext {
            effect,
            revision: self.effect_revision
                + u64::from(
                    self.pending_change
                        .as_ref()
                        .is_some_and(|pending| pending.can_apply),
                ),
            seed: self.preview_seed,
            backend: CheckpointBackendId::new("cpu-reference"),
            host_input: self.driver.instance.host_input_epoch(),
        }
    }

    pub fn new_effect(&mut self) {
        self.material_drafts = Default::default();
        self.interaction_source = None;
        self.saved_source_bytes = None;
        self.effect = blank_effect();
        self.preview_loop = PreviewLoop::default();
        self.unsaved_starter = Some(self.effect.clone());
        self.solo_emitter = None;
        self.invalidate_effect_checkpoints();
        self.set_preview(
            compile_preview(&self.effect, self.preview_seed).expect("blank effect must compile"),
        );
        self.source_path = None;
        self.selection = Selection::for_effect(&self.effect);
        self.material_target = Default::default();
        self.selected_emitter_region = None;
        self.locks = LockState::default();
        self.diagnostics = self.effect.validation_report();
        self.last_diff = EffectDiff::default();
        self.pending_change = None;
        self.driver.clock.restart();
        self.playing = false;
        self.dirty = true;
        self.saved_effect = None;
        self.history.clear();
        self.operation_order = Default::default();
        self.history_generation = self.history_generation.wrapping_add(1);
        self.ui_revision += 1;
    }

    #[cfg(test)]
    pub fn open(&mut self, path: impl AsRef<Path>) -> Result<(), SessionError> {
        let path = path.as_ref();
        let effect = EffectAsset::load_ron(path)?;
        let preview = compile_preview(&effect, self.preview_seed)?;
        self.install_open_document(path, effect, preview);
        Ok(())
    }

    pub(crate) fn open_compiled_effect(
        &mut self,
        path: impl AsRef<Path>,
        effect: EffectAsset,
        compiled: Arc<CompiledEffect>,
    ) {
        debug_assert_eq!(compiled.source, effect.id);
        let preview = EffectInstance::with_seed(compiled, self.preview_seed);
        self.install_open_document(path.as_ref(), effect, preview);
    }

    /// Installs a freshly compiled project root after an external semantic material edit.
    ///
    /// Material programs live outside the effect asset, so changing one does not pass through the
    /// normal effect command history. Keeping the session preview in sync here prevents the next
    /// ordinary effect edit from trying to compile a project material as a standalone effect.
    pub(crate) fn install_compiled_project_root(
        &mut self,
        compiled: Arc<CompiledEffect>,
    ) -> Result<(), CompileError> {
        debug_assert_eq!(compiled.source, self.effect.id);
        let candidate = self.interaction_source.as_ref().or_else(|| {
            self.pending_change
                .as_ref()
                .filter(|pending| pending.can_apply)
                .map(|pending| pending.preview.candidate())
        });
        let preview = if self.solo_emitter.is_none() && candidate.is_none() {
            EffectInstance::with_seed(compiled, self.preview_seed)
        } else {
            compile_preview_with_solo_and_material_programs(
                candidate.unwrap_or(&self.effect),
                self.preview_seed,
                self.solo_emitter,
                &compiled.material_programs,
            )?
        };
        self.invalidate_effect_checkpoints();
        self.set_edited_preview(preview);
        self.samples.clear();
        self.diagnostics = self.effect.validation_report();
        Ok(())
    }

    fn install_open_document(&mut self, path: &Path, effect: EffectAsset, preview: EffectInstance) {
        let bytes = std::fs::read(path).ok();
        self.install_open_document_with_bytes(path, effect, preview, bytes);
    }

    /// Background refresh already read and validated these bytes; do no filesystem I/O on apply.
    pub(crate) fn open_refreshed_effect(
        &mut self,
        path: &Path,
        effect: EffectAsset,
        compiled: Arc<CompiledEffect>,
        bytes: Vec<u8>,
    ) {
        self.install_open_document_with_bytes(
            path,
            effect,
            EffectInstance::with_seed(compiled, self.preview_seed),
            Some(bytes),
        );
    }

    fn install_open_document_with_bytes(
        &mut self,
        path: &Path,
        effect: EffectAsset,
        preview: EffectInstance,
        bytes: Option<Vec<u8>>,
    ) {
        self.material_drafts = Default::default();
        self.interaction_source = None;
        self.saved_source_bytes = bytes;
        let mut effect = effect;
        fill_schema_defaults(&mut effect);
        self.saved_effect = Some(effect.clone());
        self.unsaved_starter = None;
        let migration = migrate_plugin_payloads(&mut effect);
        self.effect = effect;
        self.preview_loop = PreviewLoop::default();
        self.solo_emitter = None;
        self.invalidate_effect_checkpoints();
        self.set_preview(preview);
        self.source_path = Some(path.to_owned());
        self.selection = Selection::for_effect(&self.effect);
        self.material_target = Default::default();
        self.selected_emitter_region = None;
        self.locks = LockState::default();
        self.diagnostics = self.effect.validation_report();
        self.last_diff = EffectDiff::default();
        self.pending_change = None;
        self.driver.clock.restart();
        self.playing = false;
        self.dirty = !migration.upgraded.is_empty();
        if self.dirty {
            self.status = format!(
                "Upgraded {} plugin payload(s) to the installed schema — save to keep the upgrade",
                migration.upgraded.len()
            );
        }
        self.history.clear();
        self.operation_order = Default::default();
        self.history_generation = self.history_generation.wrapping_add(1);
        self.ui_revision += 1;
    }

    pub fn restore_recovery(&mut self, effect: EffectAsset, source_path: Option<PathBuf>) {
        self.unsaved_starter = None;
        self.material_drafts = Default::default();
        self.interaction_source = None;
        self.saved_source_bytes = source_path
            .as_deref()
            .and_then(|path| std::fs::read(path).ok());
        let preview = compile_preview(&effect, self.preview_seed).ok();
        let saved_effect = source_path
            .as_deref()
            .and_then(|path| EffectAsset::load_ron(path).ok())
            .map(|mut saved| {
                fill_schema_defaults(&mut saved);
                saved
            });
        self.effect = effect;
        self.preview_loop = PreviewLoop::default();
        self.solo_emitter = None;
        self.invalidate_effect_checkpoints();
        self.set_preview_opt(preview);
        self.source_path = source_path;
        self.selection = Selection::for_effect(&self.effect);
        self.material_target = Default::default();
        self.selected_emitter_region = None;
        self.locks = LockState::default();
        self.diagnostics = self.effect.validation_report();
        self.last_diff = EffectDiff::default();
        self.pending_change = None;
        self.driver.clock.restart();
        self.playing = false;
        self.saved_effect = saved_effect;
        self.update_dirty_state();
        self.history.clear();
        self.operation_order = Default::default();
        self.history_generation = self.history_generation.wrapping_add(1);
        self.ui_revision += 1;
    }

    pub fn document_revision(&self) -> u64 {
        self.effect_revision
    }

    pub fn save(&mut self) -> Result<(), AssetError> {
        let Some(path) = self.source_path.clone() else {
            return Ok(());
        };
        self.save_as(path)
    }

    pub fn save_as(&mut self, path: impl AsRef<Path>) -> Result<(), AssetError> {
        let path = path.as_ref();
        let writing_source = self.source_path.as_deref().is_some_and(|source| {
            source == path
                || source
                    .canonicalize()
                    .ok()
                    .zip(path.canonicalize().ok())
                    .is_some_and(|(source, target)| source == target)
        });
        if writing_source
            && (self
                .saved_effect
                .as_ref()
                .is_none_or(|saved| EffectAsset::load_ron(path).ok().as_ref() != Some(saved))
                || self
                    .saved_source_bytes
                    .as_ref()
                    .is_some_and(|saved| std::fs::read(path).ok().as_ref() != Some(saved)))
        {
            return Err(std::io::Error::other(
                "The source changed outside the editor. Use Save As to save a copy, or reopen the source before saving."
            ).into());
        }
        // Record the plugins the effect depends on (extensible-stages M11, §21): the installed version
        // for present plugins, the existing requirement verbatim for missing ones.
        self.effect.extensions =
            aestra_compiler::ExtensionRegistry::linked().derive_requirements(&self.effect);
        self.effect.save_ron(path)?;
        // Record our own bytes, not a possible external replacement racing the completed write.
        self.saved_source_bytes = Some(self.effect.to_pretty_ron()?.into_bytes());
        self.source_path = Some(path.to_owned());
        self.saved_effect = Some(self.effect.clone());
        self.update_dirty_state();
        self.ui_revision += 1;
        Ok(())
    }

    /// Accepts a successful external rename of the clean source currently open in the editor.
    /// Filename-only operations preserve the authored name, history and exact saved bytes.
    pub(crate) fn accept_external_source_path(&mut self, path: PathBuf) {
        self.source_path = Some(path);
        self.ui_revision += 1;
    }

    /// Relocation has verified the same clean typed document at this location.
    /// Adopt its exact bytes as the new conflict baseline without resetting history.
    pub(crate) fn accept_relocated_source(&mut self, path: PathBuf, bytes: Vec<u8>) {
        self.saved_source_bytes = Some(bytes);
        self.accept_external_source_path(path);
    }

    pub fn execute(
        &mut self,
        label: impl Into<String>,
        command: EffectCommand,
        rebuild_ui: bool,
    ) -> bool {
        let label = label.into();
        self.execute_transaction(EffectTransaction::single(label, command), rebuild_ui)
    }

    pub fn execute_transaction(
        &mut self,
        transaction: EffectTransaction,
        rebuild_ui: bool,
    ) -> bool {
        let discarded_preview = self.pending_change.take().is_some();
        let label = transaction.label.clone();
        match self
            .history
            .execute(&mut self.effect, &self.locks, transaction)
        {
            Ok(diff) => {
                if !diff.is_empty() {
                    self.operation_order
                        .record(crate::history::asset_order::Context::Effect);
                }
                self.last_diff = diff;
                self.invalidate_effect_checkpoints();
                if !discarded_preview
                    && self.preview_valid
                    && self.interaction_source.as_ref() == Some(&self.effect)
                {
                    // Releasing a live edit should keep the already displayed instance and its
                    // history when the committed source matches that preview exactly.
                    self.interaction_source = None;
                    self.diagnostics = self.effect.validation_report();
                } else {
                    self.refresh_preview();
                }
                self.selection.repair(&self.effect);
                self.repair_emitter_region_selection();
                self.clamp_clock();
                self.update_dirty_state();
                self.status = label;
                if rebuild_ui {
                    self.ui_revision += 1;
                }
                true
            }
            Err(error) => {
                if discarded_preview {
                    self.refresh_preview();
                }
                self.record_command_error("Edit failed", error);
                false
            }
        }
    }

    pub(crate) fn set_material_instance_parameter(
        &mut self,
        programs: &[MaterialProgram],
        instance: MaterialId,
        parameter: aestra_core::MaterialParameterId,
        value: Option<MaterialParameterValue>,
    ) -> bool {
        let mut document = MaterialAuthoringDocument::new(self.effect.clone(), programs.to_vec());
        let transaction = MaterialTransaction::single(
            "Set material parameter",
            MaterialCommand::SetMaterialInstanceParameter {
                instance,
                parameter,
                value,
            },
        );
        if let Err(error) = MaterialCommandExecutor::execute(&mut document, &transaction) {
            self.status = format!("Material edit failed: {error}");
            self.ui_revision += 1;
            return false;
        }
        let Some(replacement) = document
            .effect
            .expect("instance edits retain their effect context")
            .material_instances
            .into_iter()
            .find(|candidate| candidate.id == instance)
        else {
            self.status = "Material edit failed: instance disappeared".into();
            self.ui_revision += 1;
            return false;
        };
        self.execute(
            "Set material parameter",
            EffectCommand::SetMaterialInstance {
                id: instance,
                instance: replacement,
            },
            true,
        )
    }

    pub(crate) fn set_material_instance_render_state(
        &mut self,
        programs: &[MaterialProgram],
        instance: MaterialId,
        render_state: aestra_core::material::MaterialRenderState,
    ) -> bool {
        let mut document = MaterialAuthoringDocument::new(self.effect.clone(), programs.to_vec());
        let transaction = MaterialTransaction::single(
            "Set material render state",
            MaterialCommand::SetMaterialInstanceRenderState {
                instance,
                render_state,
            },
        );
        if let Err(error) = MaterialCommandExecutor::execute(&mut document, &transaction) {
            self.status = format!("Material edit failed: {error}");
            self.ui_revision += 1;
            return false;
        }
        let Some(replacement) = document
            .effect
            .expect("instance edits retain their effect context")
            .material_instances
            .into_iter()
            .find(|candidate| candidate.id == instance)
        else {
            self.status = "Material edit failed: instance disappeared".into();
            self.ui_revision += 1;
            return false;
        };
        self.execute(
            "Set material render state",
            EffectCommand::SetMaterialInstance {
                id: instance,
                instance: replacement,
            },
            true,
        )
    }

    pub fn set_selected_emitter_transform(
        &mut self,
        transform: EmitterTransform,
        rebuild_ui: bool,
    ) -> bool {
        let Some(selected_layer) = self.selected_layer() else {
            return false;
        };
        self.execute(
            "Transformed emitter",
            EffectCommand::SetEmitterTransform {
                id: selected_layer.id,
                transform,
            },
            rebuild_ui,
        )
    }

    /// Compiles a temporary interaction candidate without mutating the document or history.
    /// Viewport gizmos use this while dragging, then commit one normal command on release.
    pub fn preview_interaction(&mut self, transaction: EffectTransaction) -> bool {
        let preview = match CommandExecutor::preview(&self.effect, &self.locks, transaction) {
            Ok(preview) => preview,
            Err(_) => return false,
        };
        let material_programs = self.preview_material_programs();
        let Ok(runtime_preview) = compile_preview_with_solo_and_material_programs(
            preview.candidate(),
            self.preview_seed,
            self.solo_emitter,
            &material_programs,
        ) else {
            return false;
        };
        self.set_edited_preview(runtime_preview);
        self.interaction_source = Some(preview.candidate().clone());
        self.samples.clear();
        self.driver.clear_checkpoints();
        true
    }

    pub fn restore_interaction_preview(&mut self) {
        self.refresh_preview();
    }

    /// Cancellation must not restart an untouched preview (for example a no-op numeric edit).
    pub(crate) fn restore_numeric_interaction_preview(&mut self) {
        if self.interaction_source.is_some() {
            self.restore_interaction_preview();
        }
    }

    pub fn preview_transaction(&mut self, transaction: EffectTransaction) -> bool {
        let label = transaction.label.clone();
        let preview = match CommandExecutor::preview(&self.effect, &self.locks, transaction) {
            Ok(preview) => preview,
            Err(error) => {
                self.record_command_error("Preview failed", error);
                return false;
            }
        };
        let material_programs = self.preview_material_programs();
        let (diagnostics, can_apply) = match compile_preview_with_solo_and_material_programs(
            preview.candidate(),
            self.preview_seed,
            self.solo_emitter,
            &material_programs,
        ) {
            Ok(runtime_preview) => {
                self.set_preview(runtime_preview);
                self.samples.clear();
                self.driver.clock.restart();
                (preview.candidate().validation_report(), true)
            }
            Err(error) => {
                self.set_preview_opt(
                    compile_preview_with_solo_and_material_programs(
                        &self.effect,
                        self.preview_seed,
                        self.solo_emitter,
                        &material_programs,
                    )
                    .ok(),
                );
                (error.report().clone(), false)
            }
        };
        self.driver.clear_checkpoints();
        let change_count = preview.diff().changes.len();
        self.pending_change = Some(PendingChange {
            preview,
            diagnostics,
            can_apply,
        });
        self.status = if can_apply {
            format!("Reviewing {label} ({change_count} changes)")
        } else {
            format!("{label} has compiler errors and cannot be applied")
        };
        self.ui_revision += 1;
        true
    }

    pub fn apply_pending_change(&mut self) -> bool {
        let Some(pending) = self.pending_change.take() else {
            self.status = "There is no transaction to apply".into();
            return false;
        };
        if !pending.can_apply {
            self.status = "Resolve the preview diagnostics before applying".into();
            self.pending_change = Some(pending);
            self.ui_revision += 1;
            return false;
        }
        let label = pending.preview.transaction().label.clone();
        match self
            .history
            .commit_preview(&mut self.effect, &self.locks, pending.preview)
        {
            Ok(diff) => {
                if !diff.is_empty() {
                    self.operation_order
                        .record(crate::history::asset_order::Context::Effect);
                }
                self.last_diff = diff;
                self.invalidate_effect_checkpoints();
                self.selection.repair(&self.effect);
                self.repair_emitter_region_selection();
                self.refresh_preview();
                self.clamp_clock();
                self.update_dirty_state();
                self.status = format!("Applied {label}");
                self.ui_revision += 1;
                true
            }
            Err(error) => {
                self.refresh_preview();
                self.record_command_error("Apply failed", error);
                false
            }
        }
    }

    pub fn discard_pending_change(&mut self) -> bool {
        let Some(pending) = self.pending_change.take() else {
            self.status = "There is no transaction to discard".into();
            return false;
        };
        let label = pending.preview.transaction().label.clone();
        self.driver.clear_checkpoints();
        self.refresh_preview();
        self.clamp_clock();
        self.status = format!("Discarded {label}");
        self.ui_revision += 1;
        true
    }

    pub fn undo(&mut self) {
        if self.pending_change.take().is_some() {
            self.driver.clear_checkpoints();
            self.refresh_preview();
        }
        match self.history.undo(&mut self.effect) {
            Ok(Some(result)) => {
                self.operation_order
                    .step(crate::history::asset_order::Context::Effect, true);
                self.selection.repair(&self.effect);
                self.repair_emitter_region_selection();
                self.invalidate_effect_checkpoints();
                self.refresh_preview();
                self.last_diff = result.diff;
                self.clamp_clock();
                self.status = format!("Undid {}", result.label);
                self.update_dirty_state();
                self.ui_revision += 1;
            }
            Ok(None) => self.status = "Nothing to undo".into(),
            Err(error) => self.record_command_error("Undo failed", error),
        }
    }

    pub fn redo(&mut self) {
        if self.pending_change.take().is_some() {
            self.driver.clear_checkpoints();
            self.refresh_preview();
        }
        match self.history.redo(&mut self.effect) {
            Ok(Some(result)) => {
                self.operation_order
                    .step(crate::history::asset_order::Context::Effect, false);
                self.selection.repair(&self.effect);
                self.repair_emitter_region_selection();
                self.invalidate_effect_checkpoints();
                self.refresh_preview();
                self.last_diff = result.diff;
                self.clamp_clock();
                self.status = format!("Redid {}", result.label);
                self.update_dirty_state();
                self.ui_revision += 1;
            }
            Ok(None) => self.status = "Nothing to redo".into(),
            Err(error) => self.record_command_error("Redo failed", error),
        }
    }

    pub fn can_undo(&self) -> bool {
        self.history.can_undo()
    }

    pub fn can_redo(&self) -> bool {
        self.history.can_redo()
    }

    pub(crate) fn effect_undo_len(&self) -> usize {
        self.history.undo_len()
    }

    pub(crate) fn effect_edit_serial(&self) -> u64 {
        self.history.edit_serial()
    }

    pub(crate) fn effect_redo_len(&self) -> usize {
        self.history.redo_len()
    }

    pub(crate) fn history_generation(&self) -> u64 {
        self.history_generation
    }

    pub(crate) fn clear_effect_redo(&mut self) {
        self.history.clear_redo();
    }

    pub fn selected_layer_index(&self) -> Option<usize> {
        let id = self
            .selection
            .emitter(&self.effect)
            .filter(|id| self.effect.emitters.iter().any(|emitter| emitter.id == *id))
            .or_else(|| self.effect.emitters.first().map(|emitter| emitter.id))?;
        self.effect
            .emitters
            .iter()
            .position(|emitter| emitter.id == id)
    }

    pub fn selected_layer(&self) -> Option<&Emitter> {
        self.effect.emitters.get(self.selected_layer_index()?)
    }

    /// A module and the owner its commands address: `EmitterId::EFFECT_SCOPE` for a module in one of
    /// the effect's own simulation stages (fluid F2), else the emitter holding it.
    pub fn owned_module(
        &self,
        module: ModuleId,
    ) -> Option<(EmitterId, &aestra_core::ModuleInstance)> {
        let scope = EmitterId::EFFECT_SCOPE;
        if let Some(found) = self.effect.module(scope, module) {
            return Some((scope, found));
        }
        self.effect.emitters.iter().find_map(|emitter| {
            emitter
                .modules
                .iter()
                .find(|candidate| candidate.id == module)
                .map(|found| (emitter.id, found))
        })
    }

    pub fn select_emitter(&mut self, id: EmitterId) -> bool {
        let Some(emitter) = self.effect.emitters.iter().find(|emitter| emitter.id == id) else {
            self.status = "Emitter no longer exists".into();
            return false;
        };
        if self.selection.primary == aestra_authoring::SemanticTarget::Emitter(id)
            && self.selected_emitter_region.is_none()
        {
            return false;
        }
        let name = emitter.name.clone();
        self.selection.select_emitter(id);
        self.selected_emitter_region = None;
        self.status = format!("Selected {name}");
        self.ui_revision += 1;
        true
    }

    pub fn select_emitter_region(&mut self, emitter: EmitterId, region: EmitterRegionId) -> bool {
        let Some(layer) = self.effect.emitters.iter().find(|item| item.id == emitter) else {
            self.status = "Emitter no longer exists".into();
            return false;
        };
        if layer.timeline_region(region).is_none() {
            self.status = "Emitter region no longer exists".into();
            return false;
        }
        let changed = self.selection.primary != aestra_authoring::SemanticTarget::Emitter(emitter)
            || self.selected_emitter_region != Some(region);
        self.selection.select_emitter(emitter);
        self.selected_emitter_region = Some(region);
        if changed {
            self.status = format!("Selected {} region", layer.name);
            self.ui_revision += 1;
        }
        changed
    }

    pub fn selected_emitter_region(&self) -> Option<EmitterRegion> {
        let emitter = self.selected_layer()?;
        Some(
            self.selected_emitter_region
                .and_then(|region| emitter.timeline_region(region))
                .unwrap_or_else(|| emitter.timeline_regions()[0]),
        )
    }

    fn repair_emitter_region_selection(&mut self) {
        let Some(region) = self.selected_emitter_region else {
            return;
        };
        let valid = self
            .selection
            .emitter(&self.effect)
            .and_then(|emitter| self.effect.emitters.iter().find(|item| item.id == emitter))
            .is_some_and(|emitter| emitter.timeline_region(region).is_some());
        if !valid {
            self.selected_emitter_region = None;
        }
    }

    pub fn select_effect_clip(&mut self, id: EffectClipId) -> bool {
        let Some(clip) = self.effect.effect_clips.iter().find(|clip| clip.id == id) else {
            self.status = "Effect clip no longer exists".into();
            return false;
        };
        if self.selection.primary == aestra_authoring::SemanticTarget::EffectClip(id) {
            return false;
        }
        let source = clip.source;
        self.selection.select_effect_clip(id);
        self.selected_emitter_region = None;
        self.status = format!("Selected effect clip {source}");
        self.ui_revision += 1;
        true
    }

    pub fn select_marker(&mut self, id: aestra_core::MarkerId) -> bool {
        let Some(marker) = self.effect.markers.iter().find(|marker| marker.id == id) else {
            self.status = "Marker no longer exists".into();
            return false;
        };
        if self.selection.primary == aestra_authoring::SemanticTarget::Marker(id) {
            return false;
        }
        let name = marker.name.clone();
        self.selection.select_marker(id);
        self.selected_emitter_region = None;
        self.status = format!("Selected marker {name}");
        self.ui_revision += 1;
        true
    }

    pub fn select_choreography_event(&mut self, id: aestra_core::ChoreographyEventId) -> bool {
        let Some(event) = self
            .effect
            .choreography_events
            .iter()
            .find(|event| event.id == id)
        else {
            self.status = "Choreography event no longer exists".into();
            return false;
        };
        if self.selection.primary == aestra_authoring::SemanticTarget::ChoreographyEvent(id) {
            return false;
        }
        let name = event.name.clone();
        self.selection.select_choreography_event(id);
        self.selected_emitter_region = None;
        self.status = format!("Selected choreography event {name}");
        self.ui_revision += 1;
        true
    }

    pub fn add_layer(&mut self) {
        let index = self.effect.emitters.len();
        let mut emitter = default_layer(index);
        emitter.duration = self.effect.duration;
        if let (Some(renderer), Some(material)) =
            (emitter.renderers.first_mut(), self.effect.materials.first())
        {
            renderer.material = material.id;
        }
        let id = emitter.id;
        if self.execute(
            "Added emitter layer",
            EffectCommand::AddEmitter { emitter, index },
            true,
        ) {
            self.selection.select_emitter(id);
        }
    }

    pub fn set_effect_name(&mut self, name: impl Into<String>) -> bool {
        let name = name.into();
        if self.effect.name == name {
            return false;
        }
        self.execute(
            "Renamed effect",
            EffectCommand::SetEffectName { name },
            true,
        )
    }

    pub fn set_effect_playback_mode(&mut self, mode: EffectPlaybackMode) -> bool {
        if self.effect.playback_mode == mode {
            return false;
        }
        let frame = self.frame();
        let playing = self.playing;
        let changed = self.execute(
            "Changed effect playback mode",
            EffectCommand::SetEffectPlaybackMode { mode },
            true,
        );
        if changed {
            self.restore_preview_frame(frame);
            self.playing = playing;
            self.status = "Changed effect playback mode".into();
        }
        changed
    }

    pub fn set_selected_emitter_name(&mut self, name: impl Into<String>) -> bool {
        let Some(selected_layer) = self.selected_layer() else {
            return false;
        };
        self.set_emitter_name(selected_layer.id, name)
    }

    pub fn set_emitter_name(&mut self, id: EmitterId, name: impl Into<String>) -> bool {
        let name = name.into();
        if self
            .effect
            .emitters
            .iter()
            .find(|emitter| emitter.id == id)
            .is_none_or(|emitter| emitter.name == name)
        {
            return false;
        }
        self.execute(
            "Renamed emitter",
            EffectCommand::SetEmitterName { id, name },
            true,
        )
    }

    pub fn set_selected_emitter_enabled(&mut self, enabled: bool) -> bool {
        let Some(selected_layer) = self.selected_layer() else {
            return false;
        };
        let emitter = selected_layer;
        if emitter.enabled == enabled {
            return false;
        }
        self.execute(
            "Changed emitter enabled state",
            EffectCommand::SetEmitterEnabled {
                id: emitter.id,
                enabled,
            },
            true,
        )
    }

    pub fn set_emitter_display_color(&mut self, id: EmitterId, color: Option<[f32; 4]>) -> bool {
        if self
            .effect
            .emitters
            .iter()
            .find(|emitter| emitter.id == id)
            .is_none_or(|emitter| emitter.display_color == color)
        {
            return false;
        }
        self.execute(
            "Changed emitter display color",
            EffectCommand::SetEmitterDisplayColor { id, color },
            true,
        )
    }

    pub fn set_selected_emitter_capacity(&mut self, max_particles: u32) -> bool {
        let Some(selected_layer) = self.selected_layer() else {
            return false;
        };
        let emitter = selected_layer;
        if emitter.max_particles == max_particles {
            return false;
        }
        self.execute(
            "Changed emitter capacity",
            EffectCommand::SetEmitterCapacity {
                id: emitter.id,
                max_particles,
            },
            true,
        )
    }

    pub fn add_event_link(
        &mut self,
        trigger: EventTrigger,
        target: EmitterId,
    ) -> Result<EventId, EventLinkError> {
        let Some(selected_layer) = self.selected_layer() else {
            return Err(EventLinkError::TargetMissing);
        };
        let source = selected_layer.id;
        if source == target {
            return Err(EventLinkError::SameEmitter);
        }
        if !self
            .effect
            .emitters
            .iter()
            .any(|emitter| emitter.id == target)
        {
            return Err(EventLinkError::TargetMissing);
        }
        if self.effect.events.iter().any(|event| {
            event.source == source && event.target == target && event.trigger == trigger
        }) {
            return Err(EventLinkError::Duplicate);
        }
        let event = EventLink {
            id: EventId::new(),
            source,
            trigger,
            target,
            count: 1,
            inherit_velocity: 0.0,
        };
        let id = event.id;
        if self.execute(
            "Added event link",
            EffectCommand::AddEvent {
                event,
                index: self.effect.events.len(),
            },
            true,
        ) {
            Ok(id)
        } else {
            Err(EventLinkError::TargetMissing)
        }
    }

    /// Edits a particle event link in place as one undoable step (event system E0). The count is
    /// kept within the authored range and a non-finite inheritance ignored; a self-link, a missing
    /// target or a duplicate of another link is refused. `Ok(false)` when nothing changed.
    pub fn set_event_link(
        &mut self,
        id: EventId,
        edit: impl FnOnce(&mut EventLink),
    ) -> Result<bool, EventLinkError> {
        let Some(current) = self
            .effect
            .events
            .iter()
            .find(|event| event.id == id)
            .cloned()
        else {
            return Err(EventLinkError::TargetMissing);
        };
        let mut edited = current.clone();
        edit(&mut edited);
        edited.id = id;
        edited.count = edited.count.clamp(1, aestra_core::MAX_EVENT_LINK_COUNT);
        if !edited.inherit_velocity.is_finite() {
            edited.inherit_velocity = current.inherit_velocity;
        }
        if edited == current {
            return Ok(false);
        }
        if edited.source == edited.target {
            return Err(EventLinkError::SameEmitter);
        }
        if !self
            .effect
            .emitters
            .iter()
            .any(|emitter| emitter.id == edited.target)
        {
            return Err(EventLinkError::TargetMissing);
        }
        if self.effect.events.iter().any(|event| {
            event.id != id
                && event.source == edited.source
                && event.target == edited.target
                && event.trigger == edited.trigger
        }) {
            return Err(EventLinkError::Duplicate);
        }
        Ok(self.execute(
            "Edited event link",
            EffectCommand::SetEvent { id, event: edited },
            true,
        ))
    }

    /// Runtime warnings about the preview (event system E0): each event link whose children the
    /// GPU could not all spawn, with the effect path Diagnostics navigates to.
    pub(crate) fn preview_runtime_report(&self) -> ValidationReport {
        let mut report = ValidationReport::default();
        for (index, event) in self.effect.events.iter().enumerate() {
            let Some(&dropped) = self.event_link_drops.get(&event.id) else {
                continue;
            };
            let name = |id: EmitterId| {
                self.effect
                    .emitters
                    .iter()
                    .find(|emitter| emitter.id == id)
                    .map_or_else(|| id.to_string(), |emitter| emitter.name.clone())
            };
            report.push(aestra_core::Diagnostic {
                severity: aestra_core::DiagnosticSeverity::Warning,
                code: aestra_core::DiagnosticCode::InvalidValue,
                path: format!("effect.events[{index}].count"),
                message: format!(
                    "{} → {}: {dropped} children could not be spawned in the preview \
                     (per-tick event list or free particle slots full)",
                    name(event.source),
                    name(event.target)
                ),
            });
        }
        report
    }

    pub fn remove_event_link(&mut self, id: EventId) -> bool {
        if !self.effect.events.iter().any(|event| event.id == id) {
            return false;
        }
        self.execute(
            "Removed event link",
            EffectCommand::RemoveEvent { id },
            true,
        )
    }

    pub fn duplicate_selected_layer(&mut self) {
        let Some(selected_layer) = self.selected_layer() else {
            return;
        };
        let id = selected_layer.id;
        let Some(command) = EffectCommand::duplicate_emitter(&self.effect, id) else {
            self.status = "Selected emitter no longer exists".into();
            return;
        };
        let duplicate = match &command {
            EffectCommand::AddEmitter { emitter, .. } => emitter.id,
            _ => unreachable!(),
        };
        if self.execute("Duplicated emitter layer", command, true) {
            self.selection.select_emitter(duplicate);
        }
    }

    pub fn add_module(&mut self, module: ModuleInstance) {
        let Some(selected_layer) = self.selected_layer() else {
            return;
        };
        let emitter = selected_layer;
        let emitter_id = emitter.id;
        let index = emitter
            .modules
            .iter()
            .rposition(|item| item.stage == module.stage)
            .map_or(emitter.modules.len(), |index| index + 1);
        let module_id = module.id;
        if self.execute(
            "Added module",
            EffectCommand::AddModule {
                emitter: emitter_id,
                module,
                index,
            },
            true,
        ) {
            self.selection.primary = aestra_authoring::SemanticTarget::Module(module_id);
        }
    }

    #[cfg(test)]
    pub fn set_module_parameter(&mut self, module: ModuleId, parameter: &str, value: Value) {
        let Some(selected_layer) = self.selected_layer() else {
            return;
        };
        let emitter = selected_layer.id;
        self.execute(
            format!("Changed {parameter}"),
            EffectCommand::SetModuleParameter {
                emitter,
                module,
                parameter: parameter.into(),
                value,
            },
            true,
        );
    }

    pub(crate) fn set_active_module_property_value(
        &mut self,
        module: ModuleId,
        parameter: &str,
        value: Value,
        label: impl Into<String>,
    ) -> bool {
        let Some(selected_layer) = self.selected_layer() else {
            return false;
        };
        if let Some(mut effect_parameter) = self.bound_effect_parameter(module, parameter) {
            let id = effect_parameter.id;
            effect_parameter.default = value;
            return self.execute(
                label,
                EffectCommand::SetParameter {
                    id,
                    parameter: effect_parameter,
                },
                true,
            );
        }
        let emitter = selected_layer.id;
        let Some(module_instance) = selected_layer
            .modules
            .iter()
            .find(|candidate| candidate.id == module)
        else {
            return false;
        };
        let command = if let Some(source) = module_instance.property_source(parameter)
            && source != aestra_core::PropertySource::Constant
            && module_instance
                .property_source_values
                .get(parameter)
                .is_some_and(|values| values.iter().any(|value| value.source == source))
        {
            EffectCommand::SetModulePropertySourceValue {
                emitter,
                module,
                parameter: parameter.into(),
                source,
                value,
            }
        } else {
            EffectCommand::SetModuleParameter {
                emitter,
                module,
                parameter: parameter.into(),
                value,
            }
        };
        self.execute(label, command, true)
    }

    pub fn add_curve_key(
        &mut self,
        module: ModuleId,
        parameter: &str,
        index: usize,
        key: CurveKey,
    ) {
        let Some(selected_layer) = self.selected_layer() else {
            return;
        };
        if let Some(mut effect_parameter) = self.bound_effect_parameter(module, parameter) {
            let Value::Curve(curve) = &mut effect_parameter.default else {
                return;
            };
            if index > curve.keys.len() {
                return;
            }
            curve.keys.insert(index, key);
            let id = effect_parameter.id;
            self.execute(
                format!("Added {parameter} curve key"),
                EffectCommand::SetParameter {
                    id,
                    parameter: effect_parameter,
                },
                true,
            );
            return;
        }
        let emitter = selected_layer.id;
        self.execute(
            format!("Added {parameter} curve key"),
            EffectCommand::AddCurveKey {
                emitter,
                module,
                parameter: parameter.into(),
                key,
                index,
            },
            true,
        );
    }

    pub fn set_curve_key(
        &mut self,
        module: ModuleId,
        parameter: &str,
        index: usize,
        key: CurveKey,
    ) {
        let Some(selected_layer) = self.selected_layer() else {
            return;
        };
        if let Some(mut effect_parameter) = self.bound_effect_parameter(module, parameter) {
            let Value::Curve(curve) = &mut effect_parameter.default else {
                return;
            };
            let Some(previous) = curve.keys.get_mut(index) else {
                return;
            };
            *previous = key;
            let id = effect_parameter.id;
            self.execute(
                format!("Changed {parameter} curve key"),
                EffectCommand::SetParameter {
                    id,
                    parameter: effect_parameter,
                },
                true,
            );
            return;
        }
        let emitter = selected_layer.id;
        self.execute(
            format!("Changed {parameter} curve key"),
            EffectCommand::SetCurveKey {
                emitter,
                module,
                parameter: parameter.into(),
                index,
                key,
            },
            true,
        );
    }

    pub fn remove_curve_key(&mut self, module: ModuleId, parameter: &str, index: usize) {
        let Some(selected_layer) = self.selected_layer() else {
            return;
        };
        if let Some(mut effect_parameter) = self.bound_effect_parameter(module, parameter) {
            let Value::Curve(curve) = &mut effect_parameter.default else {
                return;
            };
            if index >= curve.keys.len() {
                return;
            }
            curve.keys.remove(index);
            let id = effect_parameter.id;
            self.execute(
                format!("Removed {parameter} curve key"),
                EffectCommand::SetParameter {
                    id,
                    parameter: effect_parameter,
                },
                true,
            );
            return;
        }
        let emitter = selected_layer.id;
        self.execute(
            format!("Removed {parameter} curve key"),
            EffectCommand::RemoveCurveKey {
                emitter,
                module,
                parameter: parameter.into(),
                index,
            },
            true,
        );
    }

    pub fn add_gradient_key(
        &mut self,
        module: ModuleId,
        parameter: &str,
        index: usize,
        key: ColorKey,
    ) {
        let Some(selected_layer) = self.selected_layer() else {
            return;
        };
        if let Some(mut effect_parameter) = self.bound_effect_parameter(module, parameter) {
            let Value::Gradient(gradient) = &mut effect_parameter.default else {
                return;
            };
            if index > gradient.keys.len() {
                return;
            }
            gradient.keys.insert(index, key);
            let id = effect_parameter.id;
            self.execute(
                format!("Added {parameter} gradient key"),
                EffectCommand::SetParameter {
                    id,
                    parameter: effect_parameter,
                },
                true,
            );
            return;
        }
        let emitter = selected_layer.id;
        self.execute(
            format!("Added {parameter} gradient key"),
            EffectCommand::AddGradientKey {
                emitter,
                module,
                parameter: parameter.into(),
                key,
                index,
            },
            true,
        );
    }

    pub fn set_gradient_key(
        &mut self,
        module: ModuleId,
        parameter: &str,
        index: usize,
        key: ColorKey,
    ) {
        let Some(selected_layer) = self.selected_layer() else {
            return;
        };
        if let Some(mut effect_parameter) = self.bound_effect_parameter(module, parameter) {
            let Value::Gradient(gradient) = &mut effect_parameter.default else {
                return;
            };
            let Some(previous) = gradient.keys.get_mut(index) else {
                return;
            };
            *previous = key;
            let id = effect_parameter.id;
            self.execute(
                format!("Changed {parameter} gradient key"),
                EffectCommand::SetParameter {
                    id,
                    parameter: effect_parameter,
                },
                true,
            );
            return;
        }
        let emitter = selected_layer.id;
        self.execute(
            format!("Changed {parameter} gradient key"),
            EffectCommand::SetGradientKey {
                emitter,
                module,
                parameter: parameter.into(),
                index,
                key,
            },
            true,
        );
    }

    pub fn remove_gradient_key(&mut self, module: ModuleId, parameter: &str, index: usize) {
        let Some(selected_layer) = self.selected_layer() else {
            return;
        };
        if let Some(mut effect_parameter) = self.bound_effect_parameter(module, parameter) {
            let Value::Gradient(gradient) = &mut effect_parameter.default else {
                return;
            };
            if index >= gradient.keys.len() {
                return;
            }
            gradient.keys.remove(index);
            let id = effect_parameter.id;
            self.execute(
                format!("Removed {parameter} gradient key"),
                EffectCommand::SetParameter {
                    id,
                    parameter: effect_parameter,
                },
                true,
            );
            return;
        }
        let emitter = selected_layer.id;
        self.execute(
            format!("Removed {parameter} gradient key"),
            EffectCommand::RemoveGradientKey {
                emitter,
                module,
                parameter: parameter.into(),
                index,
            },
            true,
        );
    }

    fn bound_effect_parameter(&self, module: ModuleId, input: &str) -> Option<EffectParameter> {
        let parameter_id = self
            .selected_layer()?
            .modules
            .iter()
            .find(|candidate| candidate.id == module)?
            .bindings
            .get(input)?;
        self.effect
            .parameters
            .iter()
            .find(|parameter| parameter.id == *parameter_id)
            .cloned()
    }

    pub fn toggle_module(&mut self, id: ModuleId) {
        let Some((owner, module)) = self.owned_module(id) else {
            self.status = "Module no longer exists".into();
            return;
        };
        let enabled = !module.enabled;
        self.execute(
            "Toggled module",
            EffectCommand::SetModuleEnabled {
                emitter: owner,
                module: id,
                enabled,
            },
            true,
        );
    }

    pub fn move_module(&mut self, id: ModuleId, direction: i8) {
        let Some(selected_layer) = self.selected_layer() else {
            return;
        };
        let emitter = selected_layer;
        let Some(index) = emitter.modules.iter().position(|module| module.id == id) else {
            self.status = "Module no longer exists".into();
            return;
        };
        let stage = &emitter.modules[index].stage;
        let sibling = if direction < 0 {
            emitter.modules[..index]
                .iter()
                .rposition(|module| &module.stage == stage)
        } else {
            emitter.modules[index + 1..]
                .iter()
                .position(|module| &module.stage == stage)
                .map(|offset| index + offset + 1)
        };
        let Some(target) = sibling else {
            self.status = "Module is already at the edge of its stage".into();
            return;
        };
        self.execute(
            "Reordered module",
            EffectCommand::MoveModule {
                emitter: emitter.id,
                module: id,
                index: target,
            },
            true,
        );
    }

    /// Drag-reorders `dragged` to just before (`after = false`) or just after (`after = true`) `target`
    /// within the selected emitter (§28.4). Both must be in the same lifecycle/simulation stage — a
    /// module keeps its stage; drag only changes order within it. Undoable as a single move.
    pub fn reorder_module_relative(&mut self, dragged: ModuleId, target: ModuleId, after: bool) {
        let Some(emitter) = self.selected_layer() else {
            return;
        };
        let Some(old) = emitter
            .modules
            .iter()
            .position(|module| module.id == dragged)
        else {
            return;
        };
        let Some(target_index) = emitter
            .modules
            .iter()
            .position(|module| module.id == target)
        else {
            return;
        };
        if emitter.modules[old].stage != emitter.modules[target_index].stage {
            self.status = "Modules reorder only within their stage".into();
            return;
        }
        // MoveModule removes `dragged` then inserts at `index`, so account for the shift when the
        // dragged module sits before the target.
        let target_after_removal = if old < target_index {
            target_index - 1
        } else {
            target_index
        };
        let new = target_after_removal + usize::from(after);
        if new == old {
            return;
        }
        self.execute(
            "Reordered module",
            EffectCommand::MoveModule {
                emitter: emitter.id,
                module: dragged,
                index: new,
            },
            true,
        );
    }

    pub fn duplicate_module(&mut self, id: ModuleId) {
        let Some(selected_layer) = self.selected_layer() else {
            return;
        };
        let emitter = selected_layer.id;
        let Some(command) = EffectCommand::duplicate_module(&self.effect, emitter, id) else {
            self.status = "Module no longer exists".into();
            return;
        };
        let duplicate = match &command {
            EffectCommand::AddModule { module, .. } => module.id,
            _ => unreachable!(),
        };
        if self.execute("Duplicated module", command, true) {
            self.selection.primary = aestra_authoring::SemanticTarget::Module(duplicate);
        }
    }

    pub fn add_sprite_renderer(&mut self) {
        let Some(selected_layer) = self.selected_layer() else {
            return;
        };
        let emitter = selected_layer;
        let Some(material) = self.effect.materials.first().map(|material| material.id) else {
            self.status = "This effect has no sprite material".into();
            return;
        };
        let renderer = RendererInstance::sprite(material);
        let renderer_id = renderer.id;
        if self.execute(
            "Added sprite renderer",
            EffectCommand::AddRenderer {
                emitter: emitter.id,
                renderer,
                index: emitter.renderers.len(),
            },
            true,
        ) {
            self.selection.primary = aestra_authoring::SemanticTarget::Renderer(renderer_id);
        }
    }

    pub fn add_trail_renderer(&mut self) {
        let Some(selected_layer) = self.selected_layer() else {
            return;
        };
        let emitter = selected_layer;
        if emitter.max_particles > 256
            || emitter.renderers.iter().any(|r| {
                r.enabled && matches!(r.properties, aestra_core::RendererProperties::Trail { .. })
            })
        {
            self.status =
                "Trails support at most 256 parents and one enabled Trail renderer per emitter"
                    .into();
            return;
        }
        let material = self.effect.materials.first().map(|m| m.id).or_else(|| {
            emitter
                .renderers
                .iter()
                .find(|r| {
                    matches!(
                        r.properties,
                        aestra_core::RendererProperties::Ribbon { .. }
                            | aestra_core::RendererProperties::Trail { .. }
                    )
                })
                .map(|r| r.material)
        });
        let Some(material) = material else {
            self.status = "Add a sprite material before adding a Trail renderer".into();
            return;
        };
        let mut renderer = RendererInstance::sprite(material);
        renderer.renderer_type = aestra_core::RendererTypeId(aestra_core::RENDERER_TRAIL.into());
        renderer.properties = aestra_core::RendererProperties::Trail {
            width: 1.0,
            sample_interval: 0.025,
            lifetime: 0.65,
            max_points: 32,
            max_trails: emitter.max_particles.saturating_mul(2),
            sampling: aestra_core::TrailSamplingMode::Time,
            sample_distance: aestra_core::default_trail_sample_distance(),
            curve_tolerance: 0.01,
            uv_mode: aestra_core::TrailUvMode::Stretch,
            tile_length: 1.0,
            end_cap: aestra_core::TrailEndCap::Flat,
        };
        let id = renderer.id;
        if self.execute(
            "Added trail renderer",
            EffectCommand::AddRenderer {
                emitter: emitter.id,
                renderer,
                index: emitter.renderers.len(),
            },
            true,
        ) {
            self.selection.primary = aestra_authoring::SemanticTarget::Renderer(id);
        }
    }

    pub fn add_beam_renderer(&mut self) {
        let Some(emitter) = self.selected_layer() else {
            return;
        };
        let mut commands = Vec::new();
        let material = emitter
            .renderers
            .iter()
            .find(|renderer| {
                matches!(
                    renderer.properties,
                    aestra_core::RendererProperties::Beam { .. }
                        | aestra_core::RendererProperties::Ribbon { .. }
                        | aestra_core::RendererProperties::Trail { .. }
                )
            })
            .map(|renderer| renderer.material)
            .unwrap_or_else(|| {
                let material =
                    MaterialDefinition::sprite("Beam Material", BlendMode::Additive, 0.1);
                let id = material.id;
                commands.push(EffectCommand::AddMaterial {
                    material,
                    index: self.effect.materials.len(),
                });
                id
            });
        let mut renderer = RendererInstance::sprite(material);
        renderer.renderer_type = aestra_core::RendererTypeId::new(aestra_core::RENDERER_BEAM);
        renderer.properties = aestra_core::RendererProperties::Beam {
            start: [-24.0, 0.0],
            end: [24.0, 0.0],
            width: 0.5,
        };
        let id = renderer.id;
        commands.push(EffectCommand::AddRenderer {
            emitter: emitter.id,
            renderer,
            index: emitter.renderers.len(),
        });
        if self.execute_transaction(
            EffectTransaction::new("Added beam renderer", commands),
            true,
        ) {
            self.selection.primary = aestra_authoring::SemanticTarget::Renderer(id);
        }
    }

    pub(crate) fn add_grid_flipbook_for_texture(
        &mut self,
        texture: aestra_core::AssetId,
        columns: u32,
        rows: u32,
        frames: u32,
        frame_rate: f32,
    ) -> bool {
        if !self
            .effect
            .assets
            .iter()
            .any(|asset| asset.id == texture && asset.kind == AssetKind::Texture)
        {
            self.status = "Select a registered texture before creating a flipbook".into();
            return false;
        }
        let max = aestra_gpu::MAX_FLIPBOOK_FRAMES as u32;
        if !(1..=max).contains(&columns)
            || !(1..=max).contains(&rows)
            || !(1..=max).contains(&frames)
            || frames > columns * rows
            || !(1.0..=120.0).contains(&frame_rate)
        {
            self.status = "Invalid flipbook grid or playback rate".into();
            return false;
        }
        let mut flipbook = FlipbookDefinition::grid(
            format!("Flipbook {}", self.effect.flipbooks.len() + 1),
            texture,
            columns,
            rows,
            frame_rate,
        );
        flipbook.frames.truncate(frames as usize);
        let id = flipbook.id;
        if self.execute(
            "Added grid flipbook",
            EffectCommand::AddFlipbook {
                flipbook,
                index: self.effect.flipbooks.len(),
            },
            true,
        ) {
            self.status = format!("Added flipbook {id}");
            return true;
        }
        false
    }

    pub fn add_flipbook_renderer(&mut self) {
        let Some(selected_layer) = self.selected_layer() else {
            return;
        };
        let emitter = selected_layer;
        let Some(material) = self.effect.materials.first().map(|material| material.id) else {
            self.status = "This effect has no sprite material".into();
            return;
        };
        let Some(flipbook) = self.effect.flipbooks.first().map(|flipbook| flipbook.id) else {
            self.status = "Create a flipbook asset first".into();
            return;
        };
        let renderer = RendererInstance::flipbook(material, flipbook);
        let renderer_id = renderer.id;
        if self.execute(
            "Added flipbook renderer",
            EffectCommand::AddRenderer {
                emitter: emitter.id,
                renderer,
                index: emitter.renderers.len(),
            },
            true,
        ) {
            self.selection.primary = aestra_authoring::SemanticTarget::Renderer(renderer_id);
        }
    }

    pub fn set_renderer_flipbook(&mut self, id: RendererId, flipbook: AssetId) {
        self.update_flipbook_renderer(id, "Changed renderer flipbook", |properties| {
            if let RendererProperties::Flipbook {
                flipbook: current, ..
            } = properties
            {
                *current = flipbook;
            }
        });
    }

    pub fn set_flipbook_frame_rate(&mut self, id: RendererId, value: f32) {
        let Some(selected_layer) = self.selected_layer() else {
            return;
        };
        let Some(renderer) = selected_layer.renderers.iter().find(|item| item.id == id) else {
            return;
        };
        let RendererProperties::Flipbook { flipbook, .. } = renderer.properties else {
            return;
        };
        let Some(mut definition) = self
            .effect
            .flipbooks
            .iter()
            .find(|item| item.id == flipbook)
            .cloned()
        else {
            return;
        };
        let value = value.clamp(1.0, 120.0);
        if !definition.frame_durations.is_empty() || definition.frame_rate == value {
            return;
        }
        definition.frame_rate = value;
        self.execute(
            "Changed flipbook frame rate",
            EffectCommand::SetFlipbook {
                id: flipbook,
                flipbook: definition,
            },
            true,
        );
    }

    pub fn toggle_flipbook_looping(&mut self, id: RendererId) {
        let Some(selected_layer) = self.selected_layer() else {
            return;
        };
        let Some(renderer) = selected_layer.renderers.iter().find(|item| item.id == id) else {
            return;
        };
        let RendererProperties::Flipbook { flipbook, .. } = renderer.properties else {
            return;
        };
        let Some(mut definition) = self
            .effect
            .flipbooks
            .iter()
            .find(|item| item.id == flipbook)
            .cloned()
        else {
            return;
        };
        definition.looping = !definition.looping;
        self.execute(
            "Toggled flipbook looping",
            EffectCommand::SetFlipbook {
                id: flipbook,
                flipbook: definition,
            },
            true,
        );
    }

    pub fn set_flipbook_time_source(&mut self, id: RendererId, value: FlipbookTimeSource) {
        self.update_flipbook_renderer(id, "Changed flipbook time source", |properties| {
            if let RendererProperties::Flipbook { time_source, .. } = properties {
                *time_source = value;
            }
        });
    }

    pub fn set_flipbook_playback(&mut self, id: RendererId, value: FlipbookPlaybackMode) {
        self.update_flipbook_renderer(id, "Changed flipbook playback", |properties| {
            if let RendererProperties::Flipbook { playback, .. } = properties {
                *playback = value;
            }
        });
    }

    pub fn toggle_flipbook_random_start(&mut self, id: RendererId) {
        self.update_flipbook_renderer(id, "Toggled random flipbook start", |properties| {
            if let RendererProperties::Flipbook { random_start, .. } = properties {
                *random_start = !*random_start;
            }
        });
    }

    fn update_flipbook_renderer(
        &mut self,
        id: RendererId,
        label: &str,
        update: impl FnOnce(&mut RendererProperties),
    ) {
        let Some(selected_layer) = self.selected_layer() else {
            return;
        };
        let emitter = selected_layer;
        let emitter_id = emitter.id;
        let Some(mut properties) = emitter
            .renderers
            .iter()
            .find(|item| item.id == id)
            .map(|item| item.properties.clone())
        else {
            return;
        };
        update(&mut properties);
        self.execute(
            label,
            EffectCommand::SetRendererProperties {
                emitter: emitter_id,
                renderer: id,
                properties,
            },
            true,
        );
    }

    pub fn add_sprite_material(&mut self) {
        let material = MaterialDefinition::sprite(
            format!("Sprite Material {}", self.effect.materials.len() + 1),
            BlendMode::Additive,
            0.5,
        );
        let material_id = material.id;
        if self.execute(
            "Added sprite material",
            EffectCommand::AddMaterial {
                material,
                index: self.effect.materials.len(),
            },
            true,
        ) {
            self.status = format!("Added sprite material {material_id}");
        }
    }

    pub fn toggle_renderer(&mut self, id: RendererId) {
        let Some(selected_layer) = self.selected_layer() else {
            return;
        };
        let emitter = selected_layer;
        let Some(renderer) = emitter.renderers.iter().find(|renderer| renderer.id == id) else {
            self.status = "Renderer no longer exists".into();
            return;
        };
        self.execute(
            "Toggled renderer",
            EffectCommand::SetRendererEnabled {
                emitter: emitter.id,
                renderer: id,
                enabled: !renderer.enabled,
            },
            true,
        );
    }

    #[cfg(test)]
    pub fn set_renderer_material(&mut self, id: RendererId, material: MaterialId) {
        let Some(selected_layer) = self.selected_layer() else {
            return;
        };
        let emitter = selected_layer.id;
        let Some(renderer) = selected_layer
            .renderers
            .iter()
            .find(|renderer| renderer.id == id)
        else {
            self.status = "Renderer no longer exists".into();
            return;
        };
        if renderer.material == material {
            return;
        }
        self.execute(
            "Changed renderer material",
            EffectCommand::SetRendererMaterial {
                emitter,
                renderer: id,
                material,
            },
            true,
        );
    }

    pub fn set_renderer_blend(&mut self, id: RendererId, blend: BlendMode) {
        let Some(mut material) = self.renderer_material(id).cloned() else {
            self.status = "Renderer material no longer exists".into();
            return;
        };
        if material.blend == blend {
            return;
        }
        material.blend = blend;
        self.update_material("Changed material blend", material);
    }

    pub fn set_renderer_softness(&mut self, id: RendererId, value: f32) {
        let Some(mut material) = self.renderer_material(id).cloned() else {
            self.status = "Renderer material no longer exists".into();
            return;
        };
        let MaterialProperties::Sprite { softness, .. } = &mut material.properties;
        let MaterialInput::Constant(current) = softness else {
            self.status = "Material softness is bound to an effect parameter".into();
            return;
        };
        let value = value.max(0.0);
        if *current == value {
            return;
        }
        *current = value;
        self.update_material("Changed material softness", material);
    }

    #[cfg(test)]
    pub fn set_renderer_texture(&mut self, id: RendererId, value: Option<AssetId>) {
        let Some(mut material) = self.renderer_material(id).cloned() else {
            self.status = "Renderer material no longer exists".into();
            return;
        };
        let MaterialProperties::Sprite { texture, .. } = &mut material.properties;
        if *texture == value {
            return;
        }
        *texture = value;
        self.update_material("Changed material texture", material);
    }

    pub fn set_renderer_uv(&mut self, id: RendererId, component: u8, value: f32) {
        let Some(mut material) = self.renderer_material(id).cloned() else {
            self.status = "Renderer material no longer exists".into();
            return;
        };
        let MaterialProperties::Sprite { uv, .. } = &mut material.properties;
        let value = value.clamp(0.0, 1.0);
        match component {
            0 => uv.min[0] = value.min(uv.max[0]),
            1 => uv.min[1] = value.min(uv.max[1]),
            2 => uv.max[0] = value.max(uv.min[0]),
            3 => uv.max[1] = value.max(uv.min[1]),
            _ => {
                self.status = "Unknown UV component".into();
                return;
            }
        }
        self.update_material("Changed material UV bounds", material);
    }

    fn renderer_material(&self, id: RendererId) -> Option<&MaterialDefinition> {
        let renderer = self
            .selected_layer()?
            .renderers
            .iter()
            .find(|renderer| renderer.id == id)?;
        self.effect
            .materials
            .iter()
            .find(|material| material.id == renderer.material)
    }

    fn update_material(&mut self, label: &str, material: MaterialDefinition) {
        self.execute(
            label,
            EffectCommand::SetMaterial {
                id: material.id,
                material,
            },
            true,
        );
    }

    pub fn duplicate_renderer(&mut self, id: RendererId) {
        let Some(selected_layer) = self.selected_layer() else {
            return;
        };
        let emitter = selected_layer.id;
        let Some(command) = EffectCommand::duplicate_renderer(&self.effect, emitter, id) else {
            self.status = "Renderer no longer exists".into();
            return;
        };
        self.execute("Duplicated renderer", command, true);
    }

    pub(crate) fn emitter_region_timing_transaction(
        &self,
        id: EmitterId,
        region: EmitterRegionId,
        start_time: f32,
        source_offset: f32,
        duration: f32,
        label: impl Into<String>,
    ) -> Option<EffectTransaction> {
        let emitter = self
            .effect
            .emitters
            .iter()
            .find(|emitter| emitter.id == id)?;
        emitter.timeline_region(region)?;
        if emitter.regions.is_empty()
            && source_offset.abs() <= 0.000_1
            && duration + 0.000_1 >= emitter.duration
        {
            return Some(EffectTransaction::single(
                label,
                EffectCommand::SetEmitterTiming {
                    id,
                    start_time,
                    duration,
                },
            ));
        }

        let mut regions = emitter.timeline_regions();
        let edited = regions
            .iter_mut()
            .find(|candidate| candidate.id == region)?;
        edited.start_time = start_time;
        edited.source_offset = source_offset;
        edited.duration = duration;
        let source_duration = emitter.duration.max(edited.source_end());
        let mut prospective = emitter.clone();
        prospective.duration = source_duration;
        let regions = prospective.normalize_timeline_regions(regions);
        let mut commands = Vec::with_capacity(2);
        if (source_duration - emitter.duration).abs() > 0.000_1 {
            commands.push(EffectCommand::SetEmitterTiming {
                id,
                start_time: emitter.start_time,
                duration: source_duration,
            });
        }
        if regions != emitter.regions {
            commands.push(EffectCommand::SetEmitterRegions { id, regions });
        }
        (!commands.is_empty()).then(|| EffectTransaction::new(label, commands))
    }

    pub fn adjust_effect_duration(&mut self, delta: f32) {
        let duration = (self.effect.duration + delta).max(0.25);
        let mut commands = vec![EffectCommand::SetEffectDuration { duration }];
        for emitter in &self.effect.emitters {
            let start_time = emitter.start_time.min((duration - 0.05).max(0.0));
            let emitter_duration = emitter.duration.min(duration - start_time).max(0.05);
            if emitter.regions.is_empty() {
                commands.push(EffectCommand::SetEmitterTiming {
                    id: emitter.id,
                    start_time,
                    duration: emitter_duration,
                });
            } else {
                let mut regions = emitter.regions.clone();
                for region in &mut regions {
                    region.start_time = region.start_time.min((duration - 0.05).max(0.0));
                    region.duration = region
                        .duration
                        .min(duration - region.start_time)
                        .min((emitter.duration - region.source_offset).max(0.05))
                        .max(0.05);
                }
                commands.push(EffectCommand::SetEmitterRegions {
                    id: emitter.id,
                    regions,
                });
            }
        }
        self.execute_transaction(
            EffectTransaction::new("Changed effect duration", commands),
            true,
        );
    }

    fn record_command_error(&mut self, prefix: &str, error: CommandError) {
        if let CommandError::Validation(report) = &error {
            self.diagnostics = report.clone();
        }
        self.status = format!("{prefix}: {error}");
        self.ui_revision += 1;
    }

    /// Keeps the playhead within the (possibly edited) duration. Continuous playback simulates on an
    /// unwrapped clock: keep it and only re-wrap the playhead — seeking to the wrapped frame would jump
    /// the simulation back a whole number of loops, replaying stateful effects after every edit.
    fn clamp_clock(&mut self) {
        let duration = self.effect.duration;
        if self.playback_mode().is_continuous() {
            let elapsed = self.driver.clock.elapsed_time();
            self.driver.clock.seek_elapsed_seconds(elapsed, duration);
        } else {
            let frame = self.driver.clock.frame();
            self.driver.clock.seek_frame(frame, duration);
        }
    }

    fn invalidate_effect_checkpoints(&mut self) {
        self.effect_revision = self.effect_revision.wrapping_add(1);
        self.driver.clear_checkpoints();
        self.last_seek = direct_seek_plan(self.frame());
    }

    fn refresh_preview(&mut self) {
        self.interaction_source = None;
        if self.solo_emitter.is_some_and(|solo| {
            !self
                .effect
                .emitters
                .iter()
                .any(|emitter| emitter.id == solo)
        }) {
            self.solo_emitter = None;
        }
        let material_programs = self.preview_material_programs();
        match compile_preview_with_solo_and_material_programs(
            &self.effect,
            self.preview_seed,
            self.solo_emitter,
            &material_programs,
        ) {
            Ok(preview) => {
                self.set_edited_preview(preview);
                self.diagnostics = self.effect.validation_report();
            }
            Err(error) => {
                self.preview_valid = false;
                self.diagnostics = error.report().clone();
                self.samples.clear();
            }
        }
    }

    fn preview_material_programs(&self) -> Vec<MaterialProgram> {
        self.preview()
            .map(|preview| preview.effect().material_programs.clone())
            .unwrap_or_default()
    }

    fn update_dirty_state(&mut self) {
        self.dirty = !self.material_drafts.is_empty()
            || self
                .saved_effect
                .as_ref()
                .is_none_or(|saved| saved != &self.effect);
    }

    pub(crate) fn set_material_drafts(&mut self, drafts: crate::material_drafts::MaterialDrafts) {
        self.material_drafts = drafts;
        self.update_dirty_state();
        self.ui_revision += 1;
    }

    pub(crate) fn effect_is_dirty(&self) -> bool {
        self.saved_effect
            .as_ref()
            .is_none_or(|saved| saved != &self.effect)
    }

    pub(crate) fn is_untouched_starter(&self) -> bool {
        self.source_path.is_none()
            && self.material_drafts.is_empty()
            && self.pending_change.is_none()
            && self.interaction_source.is_none()
            && self.unsaved_starter.as_ref() == Some(&self.effect)
    }
}

/// A playback driver for a freshly compiled preview, with the backward-scrub checkpoint
/// cache enabled at the editor's default cadence (matching the previous `CheckpointStore::default`).
fn new_playback_driver(instance: EffectInstance) -> PlaybackDriver {
    let mut driver = PlaybackDriver::new(instance);
    driver.enable_checkpoints(CheckpointPolicy::default());
    driver
}

/// Inputs a file predates show and edit with their schema default — the value the compiler already
/// used — rather than as missing. It changes nothing the effect does, so the saved baseline gets them
/// too and the document does not open dirty for them.
fn fill_schema_defaults(effect: &mut EffectAsset) {
    aestra_compiler::ExtensionRegistry::linked().fill_missing_inputs(effect);
}

/// Plugin payloads authored against an older schema are upgraded through the plugins' migrations
/// (extensible-stages M11, §35). The file is untouched until the user saves, so the document opens
/// dirty; payloads that cannot migrate — or are newer — are left as authored.
fn migrate_plugin_payloads(effect: &mut EffectAsset) -> aestra_compiler::PayloadMigrationReport {
    aestra_compiler::ExtensionRegistry::linked().migrate_effect(effect)
}

/// The document the editor makes of an effect read from disk: its schema defaults filled, then its
/// plugin payloads migrated. Whatever compares an opened document with its source on disk compares
/// with this.
pub(crate) fn opened_form(mut effect: EffectAsset) -> EffectAsset {
    fill_schema_defaults(&mut effect);
    migrate_plugin_payloads(&mut effect);
    effect
}

fn compile_preview(effect: &EffectAsset, seed: u64) -> Result<EffectInstance, CompileError> {
    compile_preview_with_solo_and_material_programs(effect, seed, None, &[])
}

fn compile_preview_with_solo_and_material_programs(
    effect: &EffectAsset,
    seed: u64,
    solo_emitter: Option<EmitterId>,
    material_programs: &[MaterialProgram],
) -> Result<EffectInstance, CompileError> {
    let material_programs = material_programs
        .iter()
        .cloned()
        .map(|program| (program.id, program))
        .collect::<BTreeMap<_, _>>();
    let Some(solo_emitter) = solo_emitter else {
        let compiled =
            EffectCompiler::default().compile_with_material_programs(effect, &material_programs)?;
        return Ok(EffectInstance::with_seed(Arc::new(compiled), seed));
    };
    let mut preview_effect = effect.clone();
    for emitter in &mut preview_effect.emitters {
        emitter.enabled &= emitter.id == solo_emitter;
    }
    // Effect clips are top-level tracks alongside local emitters. Soloing a local emitter must
    // therefore suppress referenced effects as well as the other local emitters.
    preview_effect.effect_clips.clear();
    let compiled = EffectCompiler::default()
        .compile_with_material_programs(&preview_effect, &material_programs)?;
    Ok(EffectInstance::with_seed(Arc::new(compiled), seed))
}

fn direct_seek_plan(frame: u64) -> SeekPlan {
    SeekPlan {
        target_frame: frame,
        origin: SeekOrigin::Direct,
        replay_ticks: 0,
    }
}

fn seek_origin_label(origin: SeekOrigin) -> &'static str {
    match origin {
        SeekOrigin::Direct => "DIRECT",
        SeekOrigin::Current => "FORWARD REPLAY",
        SeekOrigin::Checkpoint { .. } => "CHECKPOINT RESTORE",
        SeekOrigin::Restart => "RESTART REPLAY",
    }
}

pub(crate) fn blank_effect() -> EffectAsset {
    let mut effect = EffectAsset::new("Untitled Effect", 2.0);
    effect.emitters.push(default_layer(0));
    effect
}

fn default_layer(index: usize) -> Emitter {
    Emitter::basic_sprite(format!("Emitter {}", index + 1), 2.0)
}

#[cfg(test)]
#[path = "tests/session_preview.rs"]
mod preview_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support;

    #[test]
    fn blank_effect_is_valid() {
        blank_effect().validate().unwrap();
    }

    /// Editing a continuous effect keeps its unwrapped simulation clock: re-wrapping only the
    /// playhead, never jumping the simulation back whole loops (which replayed fluids after edits).
    #[test]
    fn an_edit_keeps_a_continuous_effects_simulation_time() {
        let mut session = test_support::session_with_timing_slack();
        session.effect.playback_mode = aestra_core::EffectPlaybackMode::LoopContinuous;
        let duration = session.effect.duration;
        session
            .driver
            .clock
            .seek_elapsed_seconds(duration * 2.5, duration);
        let before = session.simulation_time();
        assert!(before > duration * 2.0);
        let emitter = session.selected_layer().unwrap().id;
        assert!(session.execute(
            "Transformed emitter",
            EffectCommand::SetEmitterTransform {
                id: emitter,
                transform: aestra_core::EmitterTransform {
                    translation: [4.0, 0.0, 0.0],
                    ..Default::default()
                },
            },
            false,
        ));
        assert!((session.simulation_time() - before).abs() < 1e-3);
    }

    /// A module of the effect's own simulation stage stays selected across edits (it is not "missing"
    /// just because no emitter holds it), so its viewport handle stays reachable.
    #[test]
    fn a_selected_domain_module_survives_edits() {
        aestra_fluid::link();
        let registry = aestra_compiler::ExtensionRegistry::linked();
        let mut session = EditorSession::from_test_effect(aestra_fluid::fire_effect(&registry));
        let source = session.effect.simulation_stages[0]
            .modules
            .iter()
            .find(|module| module.module_type.0 == aestra_fluid::MODULE_DENSITY_SOURCE)
            .unwrap()
            .id;
        session.selection.primary = aestra_authoring::SemanticTarget::Module(source);
        assert!(session.execute(
            "Moved module position",
            EffectCommand::SetModuleParameter {
                emitter: EmitterId::EFFECT_SCOPE,
                module: source,
                parameter: "position".into(),
                value: aestra_core::Value::Vec3([10.0, 5.0, 0.0]),
            },
            false,
        ));
        assert_eq!(
            session.selection.primary,
            aestra_authoring::SemanticTarget::Module(source)
        );
    }

    /// A file saved before a plugin input existed opens with that input at its schema default — the
    /// value the compiler used — so it is editable, and the document is not dirty for it.
    #[test]
    fn inputs_a_file_predates_open_at_their_default() {
        aestra_fluid::link();
        let registry = aestra_compiler::ExtensionRegistry::linked();
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("fire.aestra.ron");
        let mut effect = aestra_fluid::fire_effect(&registry);
        fn grid(effect: &mut EffectAsset) -> &mut BTreeMap<String, aestra_core::Value> {
            let module = effect.simulation_stages[0]
                .modules
                .iter_mut()
                .find(|module| module.module_type.0 == aestra_fluid::MODULE_GRID)
                .unwrap();
            let aestra_core::ModuleParameters::Custom(values) = &mut module.parameters else {
                unreachable!()
            };
            values
        }
        grid(&mut effect).remove("sharp_advection");
        grid(&mut effect).insert("open_top".into(), aestra_core::Value::Bool(false));
        effect.save_ron(&path).unwrap();

        let mut session = test_support::session_with_timing_slack();
        session.open(&path).unwrap();
        assert!(!session.dirty, "filling a default is not an edit");
        let values = grid(&mut session.effect);
        assert_eq!(
            values.get("sharp_advection"),
            Some(&aestra_core::Value::Bool(true))
        );
        assert_eq!(
            values.get("open_top"),
            Some(&aestra_core::Value::Bool(false)),
            "an authored value is kept"
        );
    }

    #[test]
    fn reorder_module_relative_moves_within_stage_and_is_undoable() {
        let mut session = test_support::session_with_timing_slack();
        let motion = session
            .selected_layer()
            .unwrap()
            .module_by_type(aestra_core::MODULE_MOTION)
            .unwrap()
            .id;
        let appearance = session
            .selected_layer()
            .unwrap()
            .module_by_type(aestra_core::MODULE_APPEARANCE)
            .unwrap()
            .id;
        let particle_update_order = |session: &EditorSession| -> Vec<ModuleId> {
            session
                .selected_layer()
                .unwrap()
                .modules
                .iter()
                .filter(|module| module.stage == aestra_core::StageKind::ParticleUpdate)
                .map(|module| module.id)
                .collect()
        };
        assert_eq!(particle_update_order(&session), vec![motion, appearance]);

        // Dropping Appearance before Motion puts it first.
        session.reorder_module_relative(appearance, motion, false);
        assert_eq!(particle_update_order(&session), vec![appearance, motion]);

        session.undo();
        assert_eq!(particle_update_order(&session), vec![motion, appearance]);

        // Dropping Motion after Appearance is the same reorder from the other direction.
        session.reorder_module_relative(motion, appearance, true);
        assert_eq!(particle_update_order(&session), vec![appearance, motion]);
        session.undo();

        // A cross-stage drop is rejected (Emission lives in Emitter Update).
        let emission = session
            .selected_layer()
            .unwrap()
            .module_by_type(aestra_core::MODULE_EMISSION)
            .unwrap()
            .id;
        session.reorder_module_relative(emission, motion, false);
        assert_eq!(particle_update_order(&session), vec![motion, appearance]);
    }

    #[test]
    fn interaction_preview_does_not_mutate_document_or_history() {
        let mut session = test_support::session_with_timing_slack();
        let original = session.effect.clone();
        let emitter = session.selected_layer().unwrap().id;
        let module = session
            .selected_layer()
            .unwrap()
            .module_by_type(aestra_core::MODULE_SHAPE)
            .unwrap()
            .id;

        let command = EffectCommand::SetModuleParameter {
            emitter,
            module,
            parameter: "shape".into(),
            value: Value::Shape(aestra_core::EmitterShape::Circle { radius: 42.0 }),
        };
        assert!(
            session
                .preview_interaction(EffectTransaction::single("Preview radius", command.clone(),))
        );

        assert_eq!(session.effect, original);
        assert!(!session.can_undo());
        assert!(session.pending_change.is_none());

        assert!(session.execute("Adjusted spawn shape", command, true));
        assert!(session.can_undo());
        session.undo();
        assert_eq!(session.effect, original);
    }

    #[test]
    fn edits_support_command_undo_and_redo() {
        let mut session = test_support::session_with_timing_slack();
        let original = session.effect.emitters[0].spawn_rate();
        let module = session.effect.emitters[0]
            .module_by_type(aestra_core::MODULE_EMISSION)
            .unwrap()
            .id;
        session.set_module_parameter(module, "spawn_rate", Value::Scalar(77.0));
        assert_eq!(session.effect.emitters[0].spawn_rate(), 77.0);
        assert_eq!(preview_spawn_rate(&session), 77.0);
        session.undo();
        assert_eq!(session.effect.emitters[0].spawn_rate(), original);
        assert_eq!(preview_spawn_rate(&session), original);
        session.redo();
        assert_eq!(session.effect.emitters[0].spawn_rate(), 77.0);
        assert_eq!(preview_spawn_rate(&session), 77.0);
    }

    #[test]
    fn ordinary_effect_edits_keep_project_materials_available_to_preview_compilation() {
        let effect = EffectAsset::from_ron(crate::MATERIAL_GRAPH_LAB_EFFECT_SOURCE).unwrap();
        let program = MaterialProgram::from_ron(crate::MATERIAL_GRAPH_LAB_PROGRAM_SOURCE).unwrap();
        let compiled = EffectCompiler::default()
            .compile_with_material_programs(
                &effect,
                &BTreeMap::from([(program.id, program.clone())]),
            )
            .unwrap();
        let mut session = test_support::session_with_timing_slack();
        session.open_compiled_effect(
            "assets/effects/material_graph_lab.aestra.ron",
            effect,
            Arc::new(compiled),
        );
        let emitter = session.selected_layer().unwrap().id;
        let mut transform = session.selected_layer().unwrap().transform;
        transform.translation[1] = 7.0;

        let command = EffectCommand::SetEmitterTransform {
            id: emitter,
            transform,
        };
        assert!(session.preview_interaction(EffectTransaction::single(
            "Preview semantic material emitter move",
            command.clone(),
        )));
        session.restore_interaction_preview();
        assert!(session.execute("Moved semantic material emitter", command, true,));

        let preview = session.preview().expect("preview should remain valid");
        assert!(preview.effect().material_program(program.id).is_some());
        assert!(session.diagnostics.is_valid());
    }

    #[test]
    fn dirty_state_tracks_the_saved_document_across_undo_and_redo() {
        let mut session = test_support::session_with_timing_slack();
        let module = session.effect.emitters[0]
            .module_by_type(aestra_core::MODULE_EMISSION)
            .unwrap()
            .id;
        let original = session.effect.emitters[0].spawn_rate();
        session.set_module_parameter(module, "spawn_rate", Value::Scalar(77.0));
        assert!(session.dirty);

        session.undo();
        assert_eq!(session.effect.emitters[0].spawn_rate(), original);
        assert!(!session.dirty);

        session.redo();
        assert!(session.dirty);
        let path = std::env::temp_dir().join(format!(
            "aestra-dirty-checkpoint-{}.aestra.ron",
            std::process::id()
        ));
        session.save_as(&path).unwrap();
        assert!(!session.dirty);

        session.undo();
        assert!(session.dirty);
        session.redo();
        assert!(!session.dirty);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn empty_effect_open_edit_undo_and_save_preserve_the_document() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("empty.aestra.ron");
        let effect = EffectAsset::new("Empty composition", 4.0);
        effect.save_ron(&path).unwrap();
        let mut session = test_support::session_with_timing_slack();
        session.open(&path).unwrap();
        assert!(session.selected_layer().is_none());
        assert!(session.selected_layer_index().is_none());
        assert!(session.selected_emitter_region().is_none());
        assert!(!session.set_selected_emitter_name("Missing"));
        assert!(!session.set_selected_emitter_enabled(false));
        assert!(!session.set_selected_emitter_capacity(10));
        assert!(!session.set_selected_emitter_transform(EmitterTransform::default(), true));
        session.duplicate_selected_layer();
        session.add_sprite_renderer();
        assert_eq!(session.effect, effect);
        assert!(!session.dirty);
        session.add_layer();
        assert!(session.selected_layer().is_some());
        session.undo();
        assert!(session.selected_layer().is_none());
        assert_eq!(session.effect, effect);
        session.redo();
        assert!(session.selected_layer().is_some());
        session.undo();
        session.save().unwrap();
        assert_eq!(EffectAsset::load_ron(path).unwrap(), effect);
    }

    #[test]
    fn effect_level_domain_modules_are_edited_through_the_effect_scope() {
        // Fluid F2: a module in the effect's own simulation stage resolves to the effect scope, and
        // toggling it edits the domain — never an emitter.
        let mut session = test_support::session_with_timing_slack();
        let mut stage = aestra_core::EffectSimulationStage::new(
            "Fluid",
            aestra_core::StageTypeId::new(aestra_core::AESTRA_STAGE_SIMULATION),
        );
        let mut module = aestra_core::ModuleInstance::motion([0.0; 3], 0.0, 0.0);
        module.module_type = aestra_core::ModuleTypeId::new("org.x::module/grid");
        module.parameters = aestra_core::ModuleParameters::Custom(Default::default());
        module.stage = aestra_core::StageKind::Simulation("Fluid".into());
        let id = module.id;
        stage.modules.push(module);
        session.effect.simulation_stages.push(stage);
        let emitters = session.effect.emitters.clone();

        let (owner, _) = session.owned_module(id).unwrap();
        assert_eq!(owner, EmitterId::EFFECT_SCOPE);
        session.toggle_module(id);
        assert!(!session.effect.simulation_stages[0].modules[0].enabled);
        assert_eq!(session.effect.emitters, emitters, "no emitter changed");
    }

    #[test]
    fn opening_upgrades_older_plugin_payloads_and_saving_records_plugin_requirements() {
        // Extensible-stages M11: an effect saved with an older Vortex schema (v1 called `strength`
        // `speed`) opens upgraded — and dirty, since the file is untouched until saved — and saving
        // records the plugin requirement.
        aestra_example_extension::link();
        let registry = aestra_compiler::ExtensionRegistry::linked();
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("plugin.aestra.ron");
        let mut effect = EffectAsset::new("Plugin", 2.0);
        let mut emitter = aestra_core::Emitter::basic_sprite("Swirl", 2.0);
        let mut vortex = registry
            .modules
            .instantiate(&aestra_core::ModuleTypeId::new(
                aestra_example_extension::MODULE_VORTEX,
            ))
            .unwrap();
        vortex.stage = aestra_core::StageKind::Simulation("Field Forces".into());
        vortex.schema_version = None;
        let aestra_core::ModuleParameters::Custom(values) = &mut vortex.parameters else {
            unreachable!()
        };
        values.remove("strength");
        values.insert("speed".into(), aestra_core::Value::Scalar(5.0));
        emitter.modules.push(vortex);
        emitter.simulation_stage_types.insert(
            "Field Forces".into(),
            aestra_core::StageTypeId::new(aestra_example_extension::STAGE_FIELD_FORCES),
        );
        effect.emitters.push(emitter);
        effect.save_ron(&path).unwrap();

        let mut session = test_support::session_with_timing_slack();
        session.open(&path).unwrap();
        assert!(session.dirty, "the upgrade is an unsaved change");
        assert!(session.status.contains("Upgraded 1 plugin payload"));
        let opened = session.effect.emitters[0].modules.last().unwrap();
        assert_eq!(
            opened.schema_version,
            Some(aestra_example_extension::VORTEX_SCHEMA_VERSION)
        );
        assert_eq!(
            opened.active_parameter_value("strength"),
            Some(aestra_core::Value::Scalar(5.0))
        );

        session.save().unwrap();
        let saved = EffectAsset::load_ron(&path).unwrap();
        assert_eq!(saved, session.effect);
        assert_eq!(
            saved.extensions,
            vec![aestra_core::ExtensionRequirement::new(
                aestra_example_extension::PLUGIN_ID,
                format!(
                    "^{}",
                    registry
                        .installed_manifest(&aestra_core::ExtensionId::new(
                            aestra_example_extension::PLUGIN_ID
                        ))
                        .unwrap()
                        .version
                ),
            )]
        );
        assert!(!session.dirty);
    }

    #[test]
    fn embedded_sample_never_claims_an_existing_disk_source() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("sample.aestra.ron");
        let mut disk = test_support::effect_with_timing_slack();
        disk.name = "User's newer sample".into();
        disk.save_ron(&path).unwrap();
        let source = test_support::effect_with_timing_slack()
            .to_pretty_ron()
            .unwrap();
        let session = EditorSession::from_embedded_sample(&source);
        assert!(session.source_path.is_none());
        assert_eq!(EffectAsset::load_ron(&path).unwrap(), disk);
    }

    #[test]
    fn save_preserves_external_edits_and_allows_a_separate_copy() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("source.aestra.ron");
        let copy = temporary.path().join("copy.aestra.ron");
        let mut session = test_support::session_with_timing_slack();
        session.save_as(&path).unwrap();
        let mut external = session.effect.clone();
        external.name = "External edit".into();
        external.save_ron(&path).unwrap();
        assert!(session.set_effect_name("Local edit"));
        assert!(session.save().is_err());
        assert!(session.save_as(&path).is_err());
        assert!(session.dirty);
        assert_eq!(EffectAsset::load_ron(&path).unwrap(), external);
        session.save_as(&copy).unwrap();
        assert_eq!(EffectAsset::load_ron(&copy).unwrap().name, "Local edit");
        assert!(!session.dirty);
        let mut commented = std::fs::read_to_string(&copy).unwrap();
        commented.push_str("\n// Added by an external editor\n");
        std::fs::write(&copy, &commented).unwrap();
        assert!(session.save().is_err());
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), commented);
    }

    #[test]
    fn recovered_document_preserves_source_identity_and_dirty_state() {
        let mut session = test_support::session_with_timing_slack();
        let path = std::env::temp_dir().join(format!(
            "aestra-recovery-source-{}.aestra.ron",
            std::process::id()
        ));
        session.effect.save_ron(&path).unwrap();
        let mut recovered = session.effect.clone();
        recovered.name = "Recovered name".into();

        session.restore_recovery(recovered.clone(), Some(path.clone()));

        assert_eq!(session.effect, recovered);
        assert_eq!(session.source_path.as_deref(), Some(path.as_path()));
        assert!(session.dirty);
        assert!(!session.can_undo());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn editor_save_is_loadable_by_shared_runtime() {
        let mut session = test_support::session_with_timing_slack();
        session.new_effect();
        session.add_layer();
        let path = std::env::temp_dir().join(format!(
            "aestra-editor-roundtrip-{}.aestra.ron",
            std::process::id()
        ));
        session.save_as(&path).unwrap();
        let loaded = EffectAsset::load_ron(&path).unwrap();
        assert_eq!(loaded.emitters.len(), 2);
        assert_eq!(loaded.name, "Untitled Effect");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn blank_effect_can_be_authored_reopened_and_compiled_without_ron_edits() {
        let mut session = test_support::session_with_timing_slack();
        session.new_effect();
        let blank = session.effect.clone();
        let primary = session.selected_layer().unwrap().id;

        assert!(session.set_effect_name("Impact Burst"));
        assert!(session.set_effect_playback_mode(EffectPlaybackMode::Once));
        assert!(session.set_selected_emitter_name("Core"));
        assert!(session.set_selected_emitter_capacity(256));
        session.add_layer();
        let secondary = session.selected_layer().unwrap().id;
        assert!(session.set_selected_emitter_name("Sparks"));
        assert!(session.set_selected_emitter_capacity(512));
        assert!(session.execute(
            "Timed Sparks",
            EffectCommand::SetEmitterTiming {
                id: secondary,
                start_time: 0.25,
                duration: 1.5,
            },
            false,
        ));
        assert!(
            session
                .add_event_link(EventTrigger::OnDeath, primary)
                .is_ok()
        );

        let authored = session.effect.clone();
        assert_eq!(authored.emitters.len(), 2);
        assert_eq!(authored.events.len(), 1);
        assert!(
            authored
                .validation_report()
                .diagnostics
                .iter()
                .all(|diagnostic| {
                    diagnostic.code != aestra_core::DiagnosticCode::UnsupportedEventLink
                }),
            "event links run (host bindings HB9b): no longer reported unsupported"
        );
        while session.can_undo() {
            session.undo();
        }
        assert_eq!(session.effect, blank);
        while session.can_redo() {
            session.redo();
        }
        assert_eq!(session.effect, authored);

        let path = std::env::temp_dir().join(format!(
            "aestra-blank-authoring-{}.aestra.ron",
            std::process::id()
        ));
        session.save_as(&path).unwrap();
        let loaded = EffectAsset::load_ron(&path).unwrap();
        let compiled = EffectCompiler::default().compile(&loaded).unwrap();
        assert_eq!(loaded.name, "Impact Burst");
        assert_eq!(loaded.playback_mode, EffectPlaybackMode::Once);
        assert_eq!(loaded.events[0].source, secondary);
        assert_eq!(loaded.events[0].target, primary);
        assert_eq!(compiled.emitters.len(), 2);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn event_links_reject_self_targets_and_duplicates() {
        let mut session = test_support::session_with_timing_slack();
        session.new_effect();
        let first = session.selected_layer().unwrap().id;
        assert_eq!(
            session.add_event_link(EventTrigger::OnSpawn, first),
            Err(EventLinkError::SameEmitter)
        );
        session.add_layer();
        let second = session.selected_layer().unwrap().id;
        assert!(session.add_event_link(EventTrigger::OnSpawn, first).is_ok());
        assert_eq!(
            session.add_event_link(EventTrigger::OnSpawn, first),
            Err(EventLinkError::Duplicate)
        );
        assert_eq!(session.effect.events[0].source, second);
    }

    #[test]
    fn structural_layer_commands_are_reversible_and_keep_ids() {
        let mut session = test_support::session_with_timing_slack();
        session.new_effect();
        session.add_layer();
        let added = session.selected_layer().unwrap().id;
        assert_eq!(session.effect.emitters.len(), 2);
        session.undo();
        assert_eq!(session.effect.emitters.len(), 1);
        session.redo();
        assert_eq!(session.effect.emitters.len(), 2);
        assert_eq!(session.effect.emitters[1].id, added);
        session.execute(
            "Deleted emitter layer",
            EffectCommand::RemoveEmitter { id: added },
            true,
        );
        assert_eq!(session.effect.emitters.len(), 1);
        session.undo();
        assert_eq!(session.effect.emitters.len(), 2);
        assert_eq!(session.effect.emitters[1].id, added);
    }

    #[test]
    fn renderer_texture_assignment_is_compiled_and_undoable() {
        let mut session = test_support::session_with_texture();
        let renderer = session.effect.emitters[0].renderers[0].id;
        let material = session.effect.emitters[0].renderers[0].material;
        let MaterialProperties::Sprite { texture, .. } = &session
            .effect
            .materials
            .iter()
            .find(|candidate| candidate.id == material)
            .unwrap()
            .properties;
        let texture_asset = texture.expect("textured fixture should use a texture");

        session.set_renderer_texture(renderer, None);
        let MaterialProperties::Sprite { texture, .. } = &session
            .effect
            .materials
            .iter()
            .find(|candidate| candidate.id == material)
            .unwrap()
            .properties;
        assert!(texture.is_none());

        session.set_renderer_texture(renderer, Some(texture_asset));
        let compiled = session.preview().unwrap().effect();
        assert!(compiled.material(material).unwrap().texture.is_some());

        session.undo();
        let MaterialProperties::Sprite { texture, .. } = &session
            .effect
            .materials
            .iter()
            .find(|candidate| candidate.id == material)
            .unwrap()
            .properties;
        assert!(texture.is_none());
        session.undo();
        let MaterialProperties::Sprite { texture, .. } = &session
            .effect
            .materials
            .iter()
            .find(|candidate| candidate.id == material)
            .unwrap()
            .properties;
        assert!(texture.is_some());

        session.set_renderer_uv(renderer, 0, 0.1);
        let MaterialProperties::Sprite { uv, .. } = &session
            .effect
            .materials
            .iter()
            .find(|candidate| candidate.id == material)
            .unwrap()
            .properties;
        assert_eq!(uv.min[0], 0.1);
        session.undo();
        let MaterialProperties::Sprite { uv, .. } = &session
            .effect
            .materials
            .iter()
            .find(|candidate| candidate.id == material)
            .unwrap()
            .properties;
        assert_eq!(uv.min[0], 0.0);
    }

    #[test]
    fn material_creation_and_assignment_are_undoable() {
        let mut session = test_support::session_with_timing_slack();
        let renderer = session.effect.emitters[0].renderers[0].id;
        let original_material = session.effect.emitters[0].renderers[0].material;
        let original_count = session.effect.materials.len();

        session.add_sprite_material();
        assert_eq!(session.effect.materials.len(), original_count + 1);
        let added_material = session.effect.materials.last().unwrap().id;
        session.set_renderer_material(renderer, added_material);
        assert_ne!(
            session.effect.emitters[0].renderers[0].material,
            original_material
        );

        session.undo();
        assert_eq!(
            session.effect.emitters[0].renderers[0].material,
            original_material
        );
        session.undo();
        assert_eq!(session.effect.materials.len(), original_count);
    }

    #[test]
    fn module_stack_edits_recompile_and_are_reversible() {
        let mut session = test_support::session_with_timing_slack();
        let original = session.selected_layer().unwrap().modules[0].id;
        session.duplicate_module(original);
        assert_eq!(session.selected_layer().unwrap().modules.len(), 6);
        assert!(session.preview().is_some());
        session.undo();
        assert_eq!(session.selected_layer().unwrap().modules.len(), 5);

        let emitter = session.selected_layer().unwrap().id;
        session.execute(
            "Deleted module",
            EffectCommand::RemoveModule {
                emitter,
                module: original,
            },
            true,
        );
        assert_eq!(session.selected_layer().unwrap().modules.len(), 4);
        assert!(session.preview().is_none());
        assert!(!session.diagnostics.is_valid());
        session.undo();
        assert_eq!(session.selected_layer().unwrap().modules.len(), 5);
        assert!(session.preview().is_some());
    }

    #[test]
    fn curve_key_edits_recompile_and_undo() {
        let mut session = test_support::session_with_timing_slack();
        let module = session.effect.emitters[0]
            .module_by_type(aestra_core::MODULE_APPEARANCE)
            .unwrap()
            .id;
        let original = session.effect.emitters[0].size_curve().keys[1];
        session.set_curve_key(module, "size", 1, CurveKey::new(original.time, 18.0));
        assert_eq!(session.effect.emitters[0].size_curve().keys[1].value, 18.0);
        assert!(session.preview().is_some());
        session.undo();
        assert_eq!(session.effect.emitters[0].size_curve().keys[1], original);
        assert!(session.preview().is_some());
    }

    #[test]
    fn transaction_preview_applies_as_one_undoable_edit() {
        let mut session = test_support::session_with_playback_mode(EffectPlaybackMode::LoopRestart);
        let emitter = session.effect.emitters[0].id;
        let module = session.effect.emitters[0]
            .module_by_type(aestra_core::MODULE_EMISSION)
            .unwrap()
            .id;
        let original = session.effect.emitters[0].spawn_rate();
        let transaction = EffectTransaction::new(
            "Tune emission",
            vec![
                EffectCommand::SetModuleParameter {
                    emitter,
                    module,
                    parameter: "spawn_rate".into(),
                    value: Value::Scalar(91.0),
                },
                EffectCommand::SetEffectPlaybackMode {
                    mode: EffectPlaybackMode::Once,
                },
            ],
        );

        assert!(session.preview_transaction(transaction));
        assert_eq!(session.effect.emitters[0].spawn_rate(), original);
        assert_eq!(preview_spawn_rate(&session), 91.0);
        assert_eq!(
            session
                .pending_change
                .as_ref()
                .unwrap()
                .preview
                .diff()
                .changes
                .len(),
            2
        );

        assert!(session.apply_pending_change());
        assert!(session.pending_change.is_none());
        assert_eq!(session.effect.emitters[0].spawn_rate(), 91.0);
        session.undo();
        assert_eq!(session.effect.emitters[0].spawn_rate(), original);
        assert_eq!(
            session.effect.playback_mode,
            EffectPlaybackMode::LoopRestart
        );
    }

    #[test]
    fn discarded_and_invalid_previews_never_change_the_effect() {
        let mut session = test_support::session_with_timing_slack();
        let before = session.effect.clone();
        assert!(session.preview_transaction(EffectTransaction::single(
            "Rename effect",
            EffectCommand::SetEffectName {
                name: "Candidate".into(),
            },
        )));
        assert!(session.discard_pending_change());
        assert_eq!(session.effect, before);

        let emitter = session.effect.emitters[0].id;
        let required_module = session.effect.emitters[0]
            .module_by_type(aestra_core::MODULE_EMISSION)
            .unwrap()
            .id;
        assert!(session.preview_transaction(EffectTransaction::single(
            "Delete required module",
            EffectCommand::RemoveModule {
                emitter,
                module: required_module,
            },
        )));
        let pending = session.pending_change.as_ref().unwrap();
        assert!(!pending.can_apply);
        assert!(!pending.diagnostics.is_valid());
        assert!(!session.apply_pending_change());
        assert_eq!(session.effect, before);
    }

    #[test]
    fn editor_frame_controls_are_reproducible() {
        let mut session = test_support::session_with_timing_slack();
        session.restart();
        for _ in 0..120 {
            session.advance_playback(1.0 / 120.0);
        }
        assert_eq!(session.frame(), 60);
        assert_eq!(session.time(), 1.0);
        let first = preview_samples(&mut session);

        session.restart();
        session.seek_time(1.0);
        assert_eq!(session.frame(), 60);
        assert_eq!(preview_samples(&mut session), first);

        session.step_frame(-1);
        assert_eq!(session.frame(), 59);
        assert!(!session.playing);
    }

    #[test]
    fn normal_preview_evaluation_preserves_history_but_scrubbing_invalidates_it() {
        let mut session = test_support::session_with_timing_slack();
        session.restart();
        let epoch = session.preview().unwrap().history_epoch();
        for _ in 0..20 {
            session.advance_playback(1.0 / 60.0);
            session.evaluate_preview(&mut Vec::new());
        }
        assert_eq!(session.preview().unwrap().history_epoch(), epoch);
        session.seek_time(0.75);
        assert_ne!(session.preview().unwrap().history_epoch(), epoch);
    }

    #[test]
    fn trail_seek_status_distinguishes_history_replay_from_stateless_particles() {
        let mut session = test_support::session_with_timing_slack();
        assert_eq!(session.seek_status(), "DIRECT SEEK · STATELESS");
        let mut compiled = EffectCompiler::default().compile(&session.effect).unwrap();
        compiled.emitters[0].renderers[0].kind = aestra_runtime::RendererPlanKind::Trail {
            width: 1.0,
            sample_interval: 0.025,
            lifetime: 0.65,
            max_points: 64,
            max_trails: 64,
            sampling: aestra_core::TrailSamplingMode::Distance,
            sample_distance: 1.0,
            curve_tolerance: 0.01,
            uv_mode: aestra_core::TrailUvMode::Stretch,
            tile_length: 1.0,
            end_cap: aestra_core::TrailEndCap::Flat,
        };
        session.set_preview(EffectInstance::new(Arc::new(compiled)));
        session.seek_time(0.75);
        assert_eq!(session.seek_status(), "DIRECT SEEK · GPU TRAIL REPLAY");
        assert_eq!(session.frame(), 45);
        assert!(!session.playing);
    }

    #[test]
    fn stateful_live_preview_and_scrubbing_use_exact_clock_times() {
        for mode in [
            SimulationSeekMode::CheckpointRestore,
            SimulationSeekMode::RestartReplay,
        ] {
            let mut session = test_support::session_with_timing_slack();
            session.effect.duration = 18.0;
            session.effect.playback_mode = EffectPlaybackMode::Once;
            set_seek_mode(&mut session, mode);
            session.playing = true;
            let epoch = session.driver.instance.history_epoch();
            for _ in 0..1080 {
                session.advance_playback(1.0 / 60.0);
                assert_eq!(
                    session.driver.instance.time(),
                    session.driver.clock.time(18.0)
                );
                assert_eq!(session.driver.instance.history_epoch(), epoch);
            }
            assert!(!session.playing);
            assert_eq!(session.driver.instance.time(), 18.0);
            session.seek_time(2.0);
            assert_eq!(session.driver.instance.time(), 2.0);
            session.seek_time(18.0);
            assert_eq!(session.driver.instance.time(), 18.0);
        }
    }

    #[test]
    fn preview_loop_reconstructs_particle_state_at_the_wrapped_frame() {
        let mut effect = EffectAsset::new("Stateful loop preview", 2.0);
        effect.playback_mode = EffectPlaybackMode::LoopContinuous;
        let mut emitter = Emitter::basic_sprite("Persistent", 2.0);
        emitter.modules.push(ModuleInstance::persistent());
        effect.emitters.push(emitter);
        let mut session = EditorSession::from_test_effect(effect.clone());
        assert_ne!(session.seek_mode(), SimulationSeekMode::StatelessDirect);
        session.seek_time(0.5);
        assert!(session.set_preview_loop_boundary(true));
        session.seek_time(1.0);
        assert!(session.set_preview_loop_boundary(false));
        session.toggle_preview_loop();
        session.seek_time(0.75);
        let mut samples = Vec::new();
        session.evaluate_preview(&mut samples);
        let history_epoch = session.preview().unwrap().history_epoch();
        session.playing = true;
        session.advance_playback(0.3);
        assert_eq!(session.frame(), 33);
        assert!(session.playing);
        assert_ne!(session.preview().unwrap().history_epoch(), history_epoch);

        let mut reference = EditorSession::from_test_effect(effect.clone());
        reference.seek_time(0.55);
        let mut expected = Vec::new();
        reference.evaluate_preview(&mut expected);
        assert!(!expected.is_empty());
        assert_eq!(session.preview().unwrap().time(), reference.time());
        session.evaluate_preview(&mut samples);
        assert_eq!(samples, expected);
        assert_eq!(session.effect, effect);
        assert!(!session.dirty && !session.can_undo());
        session.new_effect();
        assert!(session.preview_loop_range().is_none());
    }

    #[test]
    fn stateful_scrubbing_restores_checkpoint_and_replays() {
        let mut session = test_support::session_with_timing_slack();
        set_seek_mode(&mut session, SimulationSeekMode::CheckpointRestore);
        session.seek_time(1.0);
        assert_eq!(session.frame(), 60);
        assert_eq!(session.driver.checkpoints().unwrap().len(), 2);

        session.seek_time(0.75);
        assert_eq!(session.frame(), 45);
        assert_eq!(
            session.last_seek.origin,
            SeekOrigin::Checkpoint { frame: 30 }
        );
        let restored = preview_samples(&mut session);

        session.restart_for_replay();
        session.replay_ticks(45);
        assert_eq!(preview_samples(&mut session), restored);
    }

    #[test]
    fn effect_changes_invalidate_editor_checkpoints() {
        let mut session = test_support::session_with_timing_slack();
        set_seek_mode(&mut session, SimulationSeekMode::CheckpointRestore);
        session.seek_time(1.0);
        assert!(!session.driver.checkpoints().unwrap().is_empty());
        let module = session.effect.emitters[0]
            .module_by_type(aestra_core::MODULE_EMISSION)
            .unwrap()
            .id;
        session.set_module_parameter(module, "spawn_rate", Value::Scalar(25.0));
        assert!(session.driver.checkpoints().unwrap().is_empty());
    }

    #[test]
    fn snapshotless_stateful_seek_uses_restart_replay_fallback() {
        let mut session = test_support::session_with_timing_slack();
        set_seek_mode(&mut session, SimulationSeekMode::RestartReplay);
        session.seek_time(1.0);
        session.seek_time(0.5);
        assert_eq!(session.last_seek.origin, SeekOrigin::Restart);
        assert_eq!(session.last_seek.replay_ticks, 30);
    }

    #[test]
    fn selection_uses_semantic_emitter_id() {
        let mut session = test_support::session_with_timing_slack();
        let id = session.effect.emitters[2].id;
        assert!(session.select_emitter(id));
        assert_eq!(session.selection.emitter(&session.effect), Some(id));
    }

    #[test]
    fn flipbook_authoring_is_compiled_and_undoable() {
        let mut session = test_support::session_with_texture();
        let texture = session
            .effect
            .assets
            .iter()
            .find(|asset| asset.kind == AssetKind::Texture)
            .unwrap()
            .id;
        assert!(session.add_grid_flipbook_for_texture(texture, 3, 2, 5, 12.0));
        assert_eq!(session.effect.flipbooks.len(), 1);
        assert_eq!(session.effect.flipbooks[0].frames.len(), 5);
        assert_eq!(session.effect.flipbooks[0].frames[3].min, [0.0, 0.5]);
        session.add_flipbook_renderer();
        let renderer = session.effect.emitters[0].renderers.last().unwrap().id;
        assert!(matches!(
            session.effect.emitters[0]
                .renderers
                .last()
                .unwrap()
                .properties,
            RendererProperties::Flipbook { .. }
        ));
        session.set_flipbook_frame_rate(renderer, 15.0);
        assert_eq!(session.effect.flipbooks[0].frame_rate, 15.0);
        assert!(session.preview().is_some());
        session.undo();
        assert_eq!(session.effect.flipbooks[0].frame_rate, 12.0);
    }

    fn preview_spawn_rate(session: &EditorSession) -> f32 {
        let instruction = &session
            .preview()
            .expect("valid editor effect has a compiled preview")
            .effect()
            .emitters[0]
            .execution
            .emitter_update[0];
        match instruction {
            aestra_runtime::Instruction::Emit {
                spawn_rate: aestra_runtime::ScalarSource::Constant(spawn_rate),
                ..
            } => *spawn_rate
                .constant_value()
                .expect("editor-authored spawn rate is constant"),
            _ => panic!("first emitter instruction must be emission"),
        }
    }

    fn preview_samples(session: &mut EditorSession) -> Vec<aestra_runtime::ParticleSample> {
        let time = session.time();
        let preview = session.preview_mut().unwrap();
        preview.seek(time);
        let mut samples = Vec::new();
        preview.evaluate(&mut samples);
        samples
    }

    fn set_seek_mode(session: &mut EditorSession, mode: SimulationSeekMode) {
        let mut compiled = EffectCompiler::default().compile(&session.effect).unwrap();
        compiled.seek_mode = mode;
        session.set_preview(EffectInstance::with_seed(
            Arc::new(compiled),
            session.preview_seed,
        ));
        session.driver.clock.restart();
        session.driver.clear_checkpoints();
    }
}
