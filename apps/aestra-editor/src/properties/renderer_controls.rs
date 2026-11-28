//! Renderer actions, synchronization, and Properties card composition.

use super::*;

#[derive(Component, Debug, Clone, Copy)]
pub(super) struct RendererEnabledControl(pub(super) RendererId);

#[derive(Component, Debug, Clone, Copy)]
pub(super) enum RendererNumberControl {
    Softness(RendererId),
    RibbonWidth(RendererId),
    RibbonStrands(RendererId),
    Trail(RendererId, TrailField),
    Beam(RendererId, BeamField),
    Uv(RendererId, u8),
    FlipbookFrameRate(RendererId),
}

#[derive(Debug, Clone, Copy)]
pub(super) enum BeamField {
    StartX,
    StartY,
    EndX,
    EndY,
    Width,
}

impl BeamField {
    fn bounds(self) -> (f32, f32) {
        (
            if matches!(self, Self::Width) {
                0.001
            } else {
                -f32::MAX
            },
            f32::MAX,
        )
    }

    pub(super) fn clamp(self, value: f32) -> f32 {
        let (min, max) = self.bounds();
        value.clamp(min, max)
    }

    fn component<'a>(
        self,
        start: &'a mut [f32; 2],
        end: &'a mut [f32; 2],
        width: &'a mut f32,
    ) -> &'a mut f32 {
        match self {
            Self::StartX => &mut start[0],
            Self::StartY => &mut start[1],
            Self::EndX => &mut end[0],
            Self::EndY => &mut end[1],
            Self::Width => width,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum TrailField {
    Width,
    Interval,
    Distance,
    Tolerance,
    TileLength,
    Lifetime,
    Points,
    Capacity,
}

impl TrailField {
    pub(super) fn bounds(self) -> (f32, f32) {
        match self {
            Self::Width | Self::Lifetime => (0.001, f32::MAX),
            Self::Interval => (1.0 / 240.0, f32::MAX),
            Self::Distance | Self::Tolerance | Self::TileLength => (0.001, f32::MAX),
            Self::Points => (2.0, 64.0),
            Self::Capacity => (1.0, u32::MAX as f32),
        }
    }
    pub(super) fn clamp(self, value: f32) -> f32 {
        let (min, max) = self.bounds();
        let value = value.clamp(min, max);
        if matches!(self, Self::Points | Self::Capacity) {
            value.round()
        } else {
            value
        }
    }
    pub(super) fn step(self) -> f32 {
        match self {
            Self::Points | Self::Capacity => 1.0,
            Self::Interval => 0.005,
            Self::Tolerance => 0.005,
            _ => 0.1,
        }
    }
}

#[derive(Component, Debug, Clone, Copy)]
pub(super) struct RendererSliderControl(pub(super) RendererNumberControl);

#[derive(Component, Debug, Clone, Copy)]
pub(super) enum RendererToggleControl {
    FlipbookLooping(RendererId),
    FlipbookRandomStart(RendererId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SemanticMaterialValueSlot {
    Constant,
    RandomMinimum,
    RandomMaximum,
}

#[derive(Component, Debug, Clone)]
pub(super) struct SemanticMaterialNumberControl {
    instance: MaterialId,
    parameter: MaterialParameterId,
    slot: SemanticMaterialValueSlot,
    component: u8,
    fallback: MaterialValue,
}

#[derive(Component, Debug, Clone)]
pub(super) struct SemanticMaterialToggleControl {
    instance: MaterialId,
    parameter: MaterialParameterId,
    fallback: bool,
}

#[derive(Component, Debug, Clone)]
pub(super) struct MaterialStackPropertyNumberControl {
    program: MaterialProgramId,
    expression: MaterialExpressionId,
    property: MaterialStackProperty,
    component: u8,
    value: MaterialValue,
}

#[derive(Component, Debug, Clone, Copy)]
pub(super) struct MaterialStackPropertyToggleControl {
    program: MaterialProgramId,
    expression: MaterialExpressionId,
    property: MaterialStackProperty,
    value: bool,
}

pub(super) fn handle_renderer_action(
    action: PropertiesAction,
    session: &mut EditorSession,
    palette: &mut ModulePaletteState,
    workspace: &mut CurvesState,
    _layout: &mut WorkspaceLayout,
) -> bool {
    match action {
        PropertiesAction::AddTrailRenderer => {
            session.add_trail_renderer();
            palette.open = false;
        }
        PropertiesAction::AddBeamRenderer => {
            session.add_beam_renderer();
            palette.open = false;
        }
        PropertiesAction::AddSpriteRenderer => {
            session.add_sprite_renderer();
            palette.open = false;
        }
        PropertiesAction::AddFlipbookRenderer => {
            session.add_flipbook_renderer();
            palette.open = false;
        }
        PropertiesAction::SetRendererBlend(id, blend) => {
            session.set_renderer_blend(id, blend);
        }
        PropertiesAction::SetRendererFlipbook(id, index) => {
            if let Some(flipbook) = session
                .effect
                .flipbooks
                .get(index)
                .map(|flipbook| flipbook.id)
            {
                session.set_renderer_flipbook(id, flipbook);
            }
        }
        PropertiesAction::SetFlipbookTimeSource(id, value) => {
            session.set_flipbook_time_source(id, value);
        }
        PropertiesAction::SetTrailSampling(id, value) => {
            if let Some(command) = trail_sampling_command(session, id, value) {
                session.execute("Changed trail sampling", command, true);
            }
        }
        PropertiesAction::SetTrailUvMode(id, value) => {
            if let Some(command) = trail_uv_command(session, id, value) {
                session.execute("Changed trail UV mode", command, true);
            }
        }
        PropertiesAction::SetTrailEndCap(id, value) => {
            if let Some(command) = trail_end_cap_command(session, id, value) {
                session.execute("Changed trail end caps", command, true);
            }
        }
        PropertiesAction::SetFlipbookPlayback(id, value) => {
            session.set_flipbook_playback(id, value);
        }
        PropertiesAction::DuplicateRenderer(id) => session.duplicate_renderer(id),
        PropertiesAction::DeleteRenderer(id) => {
            if preview_renderer_deletion(session, id) {
                workspace.clear();
            }
        }
        _ => return false,
    }
    true
}

fn preview_renderer_deletion(session: &mut EditorSession, renderer: RendererId) -> bool {
    let Some(selected_layer) = session.selected_layer() else {
        return false;
    };
    let emitter = selected_layer.id;
    session.preview_transaction(EffectTransaction::single(
        "Delete renderer",
        EffectCommand::RemoveRenderer { emitter, renderer },
    ))
}

pub(super) fn sync_renderer_number_inputs(
    mut commands: Commands,
    session: Res<EditorSession>,
    controls: Query<(Entity, &RendererNumberControl), Added<RendererNumberControl>>,
) {
    for (entity, control) in &controls {
        let Some(value) = renderer_number_input_value(&session, *control) else {
            continue;
        };
        commands.trigger(UpdateNumberInput {
            entity,
            value: NumberInputValue::F32(value),
        });
    }
}

pub(super) fn sync_renderer_slider_inputs(
    mut commands: Commands,
    session: Res<EditorSession>,
    controls: Query<(Entity, &RendererSliderControl), Added<RendererSliderControl>>,
) {
    for (entity, control) in &controls {
        let Some(value) = renderer_number_input_value(&session, control.0) else {
            continue;
        };
        commands.entity(entity).insert(SliderValue(value));
    }
}

pub(super) fn sync_semantic_material_number_inputs(
    mut commands: Commands,
    session: Res<EditorSession>,
    controls: Query<(Entity, &SemanticMaterialNumberControl), Added<SemanticMaterialNumberControl>>,
) {
    for (entity, control) in &controls {
        let Some(value) = semantic_material_number_value(&session, control) else {
            continue;
        };
        commands.trigger(UpdateNumberInput {
            entity,
            value: NumberInputValue::F32(value),
        });
    }
}

pub(super) fn sync_material_stack_property_number_inputs(
    mut commands: Commands,
    controls: Query<
        (Entity, &MaterialStackPropertyNumberControl),
        Added<MaterialStackPropertyNumberControl>,
    >,
) {
    for (entity, control) in &controls {
        let Some(value) = material_value_component(&control.value, control.component) else {
            continue;
        };
        commands.trigger(UpdateNumberInput {
            entity,
            value: NumberInputValue::F32(value),
        });
    }
}

pub(super) fn handle_material_stack_property_scalar_change(
    change: On<ValueChange<f32>>,
    controls: Query<&MaterialStackPropertyNumberControl>,
    mut catalog: Option<ResMut<ProjectEffectCatalog>>,
    mut material_history: Option<ResMut<MaterialProgramEditHistory>>,
    mut history_ledger: Option<ResMut<EditorHistoryLedger>>,
    mut session: ResMut<EditorSession>,
    mut placement: crate::material_graph::semantic_placement::Context,
) {
    if !change.is_final || !change.value.is_finite() {
        return;
    }
    let Ok(control) = controls.get(change.source) else {
        return;
    };
    let Some(current) = material_value_component(&control.value, control.component) else {
        return;
    };
    if (current - change.value).abs() <= f32::EPSILON {
        return;
    }
    let mut value = control.value.clone();
    if set_material_value_component(&mut value, control.component, change.value).is_none() {
        return;
    }
    apply_material_program_edit(
        &mut session,
        catalog.as_deref_mut(),
        material_history.as_deref_mut(),
        history_ledger.as_deref_mut(),
        control.program,
        "Edited material modifier",
        &mut placement,
        |_, current, _| {
            MaterialCompiler
                .plan_stack_set_property(current, control.expression, control.property, value)
                .map(|plan| plan.replacement)
                .map_err(|error| error.to_string())
        },
    );
}

#[allow(clippy::too_many_arguments)]
pub(super) fn handle_material_stack_property_toggle_change(
    change: On<ValueChange<bool>>,
    controls: Query<&MaterialStackPropertyToggleControl>,
    mut commands: Commands,
    mut catalog: Option<ResMut<ProjectEffectCatalog>>,
    mut material_history: Option<ResMut<MaterialProgramEditHistory>>,
    mut history_ledger: Option<ResMut<EditorHistoryLedger>>,
    mut session: ResMut<EditorSession>,
    mut placement: crate::material_graph::semantic_placement::Context,
) {
    if !change.is_final {
        return;
    }
    let Ok(control) = controls.get(change.source) else {
        return;
    };
    if change.value {
        commands.entity(change.source).insert(Checked);
    } else {
        commands.entity(change.source).remove::<Checked>();
    }
    if control.value == change.value {
        return;
    }
    apply_material_program_edit(
        &mut session,
        catalog.as_deref_mut(),
        material_history.as_deref_mut(),
        history_ledger.as_deref_mut(),
        control.program,
        "Edited material modifier",
        &mut placement,
        |_, current, _| {
            MaterialCompiler
                .plan_stack_set_property(
                    current,
                    control.expression,
                    control.property,
                    MaterialValue::Bool(change.value),
                )
                .map(|plan| plan.replacement)
                .map_err(|error| error.to_string())
        },
    );
}

pub(super) fn handle_semantic_material_scalar_change(
    change: On<ValueChange<f32>>,
    controls: Query<&SemanticMaterialNumberControl>,
    catalog: Option<Res<ProjectEffectCatalog>>,
    mut session: ResMut<EditorSession>,
) {
    if !change.value.is_finite() {
        return;
    }
    let Ok(control) = controls.get(change.source) else {
        return;
    };
    if semantic_material_number_value(&session, control)
        .is_some_and(|current| (current - change.value).abs() <= f32::EPSILON)
    {
        if change.is_final {
            session.restore_interaction_preview();
        }
        return;
    }
    let Some(value) = updated_semantic_material_value(&session, control, change.value) else {
        return;
    };
    if !change.is_final {
        preview_semantic_material_value(&mut session, control.instance, control.parameter, value);
        return;
    }
    commit_semantic_material_value(
        &mut session,
        catalog.as_deref(),
        control.instance,
        control.parameter,
        value,
    );
}

fn preview_semantic_material_value(
    session: &mut EditorSession,
    instance: MaterialId,
    parameter: MaterialParameterId,
    value: MaterialParameterValue,
) -> bool {
    let Some(mut replacement) = session
        .effect
        .material_instances
        .iter()
        .find(|candidate| candidate.id == instance)
        .cloned()
    else {
        return false;
    };
    replacement.values.insert(parameter, value);
    session.preview_interaction(EffectTransaction::single(
        "Preview material parameter",
        EffectCommand::SetMaterialInstance {
            id: instance,
            instance: replacement,
        },
    ))
}

pub(super) fn handle_semantic_material_toggle_change(
    change: On<ValueChange<bool>>,
    controls: Query<&SemanticMaterialToggleControl>,
    catalog: Option<Res<ProjectEffectCatalog>>,
    mut commands: Commands,
    mut session: ResMut<EditorSession>,
) {
    if !change.is_final {
        return;
    }
    let Ok(control) = controls.get(change.source) else {
        return;
    };
    if change.value {
        commands.entity(change.source).insert(Checked);
    } else {
        commands.entity(change.source).remove::<Checked>();
    }
    let current = session
        .effect
        .material_instances
        .iter()
        .find(|instance| instance.id == control.instance)
        .and_then(|instance| instance.values.get(&control.parameter))
        .and_then(|value| match value {
            MaterialParameterValue::Constant(MaterialValue::Bool(value)) => Some(*value),
            _ => None,
        })
        .unwrap_or(control.fallback);
    if current != change.value {
        commit_semantic_material_value(
            &mut session,
            catalog.as_deref(),
            control.instance,
            control.parameter,
            MaterialParameterValue::Constant(MaterialValue::Bool(change.value)),
        );
    }
}

fn commit_semantic_material_value(
    session: &mut EditorSession,
    catalog: Option<&ProjectEffectCatalog>,
    instance: MaterialId,
    parameter: MaterialParameterId,
    value: MaterialParameterValue,
) {
    let Some(catalog) = catalog else {
        session.status = "Material program catalog is unavailable".into();
        return;
    };
    match catalog.material_programs_for_effect(&session.effect) {
        Ok(programs) => {
            session.set_material_instance_parameter(&programs, instance, parameter, Some(value));
        }
        Err(error) => session.status = format!("Material program unavailable: {error}"),
    }
}

pub(super) fn set_semantic_material_source(
    session: &mut EditorSession,
    catalog: &ProjectEffectCatalog,
    instance: MaterialId,
    parameter: MaterialParameterId,
    source: SemanticMaterialSourceChoice,
) -> bool {
    let programs = match catalog.material_programs_for_effect(&session.effect) {
        Ok(programs) => programs,
        Err(error) => {
            session.status = format!("Material program unavailable: {error}");
            return false;
        }
    };
    let Some(material_instance) = session
        .effect
        .material_instances
        .iter()
        .find(|candidate| candidate.id == instance)
    else {
        session.status = "Material instance is no longer available".into();
        return false;
    };
    let Some(program) = programs
        .iter()
        .find(|program| program.id == material_instance.program.id())
    else {
        session.status = format!(
            "Material program {} is unavailable",
            material_instance.program.id()
        );
        return false;
    };
    let controls = match MaterialCompiler.reflect_controls(program, Some(material_instance)) {
        Ok(controls) => controls,
        Err(error) => {
            session.status = format!("Material controls unavailable: {error}");
            return false;
        }
    };
    let Some(descriptor) = controls
        .parameters
        .iter()
        .find(|descriptor| descriptor.id == parameter)
    else {
        session.status = "Material parameter is no longer available".into();
        return false;
    };
    if !semantic_material_source_is_supported(descriptor, source, session) {
        session.status = "That material source is incompatible with this parameter".into();
        return false;
    }
    let value = match source {
        SemanticMaterialSourceChoice::Constant => {
            let Some(value) = semantic_material_constant_value(descriptor, session) else {
                session.status = "No compatible constant value is available".into();
                return false;
            };
            MaterialParameterValue::Constant(value)
        }
        SemanticMaterialSourceChoice::RandomRange => {
            if let Some(MaterialParameterValue::RandomRange { .. }) = &descriptor.current_value {
                descriptor
                    .current_value
                    .clone()
                    .expect("matched material range must exist")
            } else {
                let Some(value) = semantic_material_constant_value(descriptor, session) else {
                    session.status = "No compatible random-range value is available".into();
                    return false;
                };
                MaterialParameterValue::RandomRange {
                    min: value.clone(),
                    max: value,
                    domain: descriptor.evaluation_domain,
                }
            }
        }
        SemanticMaterialSourceChoice::EffectParameter(parameter) => {
            MaterialParameterValue::EffectParameter(parameter)
        }
        SemanticMaterialSourceChoice::EmitterParameter(parameter) => {
            MaterialParameterValue::EmitterParameter(parameter)
        }
    };
    session.set_material_instance_parameter(&programs, instance, parameter, Some(value))
}

pub(super) fn set_semantic_material_render_state(
    session: &mut EditorSession,
    catalog: &ProjectEffectCatalog,
    instance: MaterialId,
    render_state: MaterialRenderState,
) -> bool {
    let programs = match catalog.material_programs_for_effect(&session.effect) {
        Ok(programs) => programs,
        Err(error) => {
            session.status = format!("Material program unavailable: {error}");
            return false;
        }
    };
    session.set_material_instance_render_state(&programs, instance, render_state)
}

fn semantic_material_source_is_supported(
    descriptor: &MaterialControlDescriptor,
    source: SemanticMaterialSourceChoice,
    session: &EditorSession,
) -> bool {
    let (kind, binding) = match source {
        SemanticMaterialSourceChoice::Constant => (MaterialControlSource::Constant, None),
        SemanticMaterialSourceChoice::RandomRange => (MaterialControlSource::RandomRange, None),
        SemanticMaterialSourceChoice::EffectParameter(parameter) => {
            (MaterialControlSource::EffectParameter, Some(parameter))
        }
        SemanticMaterialSourceChoice::EmitterParameter(parameter) => {
            (MaterialControlSource::EmitterParameter, Some(parameter))
        }
    };
    descriptor.supported_sources.contains(&kind)
        && binding.is_none_or(|binding| {
            session.effect.parameters.iter().any(|parameter| {
                parameter.id == binding
                    && parameter.exposed
                    && descriptor
                        .value_type
                        .accepts_effect_value(&parameter.default)
            })
        })
}

fn semantic_material_constant_value(
    descriptor: &MaterialControlDescriptor,
    session: &EditorSession,
) -> Option<MaterialValue> {
    match descriptor.current_value.as_ref() {
        Some(MaterialParameterValue::Constant(value)) => Some(value.clone()),
        Some(MaterialParameterValue::RandomRange { min, max, .. }) => {
            midpoint_material_value(min, max)
        }
        Some(
            MaterialParameterValue::EffectParameter(_)
            | MaterialParameterValue::EmitterParameter(_),
        )
        | None => descriptor
            .default_value
            .clone()
            .or_else(|| fallback_material_value(descriptor.value_type, session)),
    }
}

fn midpoint_material_value(min: &MaterialValue, max: &MaterialValue) -> Option<MaterialValue> {
    fn midpoint(min: f32, max: f32) -> f32 {
        min + (max - min) * 0.5
    }
    match (min, max) {
        (MaterialValue::Float(min), MaterialValue::Float(max)) => {
            Some(MaterialValue::Float(midpoint(*min, *max)))
        }
        (MaterialValue::Vec2(min), MaterialValue::Vec2(max)) => Some(MaterialValue::Vec2([
            midpoint(min[0], max[0]),
            midpoint(min[1], max[1]),
        ])),
        (MaterialValue::Vec3(min), MaterialValue::Vec3(max)) => Some(MaterialValue::Vec3([
            midpoint(min[0], max[0]),
            midpoint(min[1], max[1]),
            midpoint(min[2], max[2]),
        ])),
        (MaterialValue::Vec4(min), MaterialValue::Vec4(max)) => Some(MaterialValue::Vec4([
            midpoint(min[0], max[0]),
            midpoint(min[1], max[1]),
            midpoint(min[2], max[2]),
            midpoint(min[3], max[3]),
        ])),
        (MaterialValue::ColorSrgb(min), MaterialValue::ColorSrgb(max)) => {
            Some(MaterialValue::ColorSrgb([
                midpoint(min[0], max[0]),
                midpoint(min[1], max[1]),
                midpoint(min[2], max[2]),
                midpoint(min[3], max[3]),
            ]))
        }
        _ => None,
    }
}

fn fallback_material_value(
    value_type: MaterialValueType,
    session: &EditorSession,
) -> Option<MaterialValue> {
    match value_type {
        MaterialValueType::Float => Some(MaterialValue::Float(0.0)),
        MaterialValueType::Vec2 => Some(MaterialValue::Vec2([0.0; 2])),
        MaterialValueType::Vec3 => Some(MaterialValue::Vec3([0.0; 3])),
        MaterialValueType::Vec4 => Some(MaterialValue::Vec4([0.0; 4])),
        MaterialValueType::Color => Some(MaterialValue::ColorSrgb([1.0; 4])),
        MaterialValueType::Texture2D(_) => session
            .effect
            .assets
            .iter()
            .find(|asset| asset.kind == AssetKind::Texture)
            .map(|asset| MaterialValue::Texture2D(asset.id)),
        MaterialValueType::Bool => Some(MaterialValue::Bool(false)),
    }
}

fn semantic_material_number_value(
    session: &EditorSession,
    control: &SemanticMaterialNumberControl,
) -> Option<f32> {
    let authored = session
        .effect
        .material_instances
        .iter()
        .find(|instance| instance.id == control.instance)
        .and_then(|instance| instance.values.get(&control.parameter));
    let value = match (control.slot, authored) {
        (SemanticMaterialValueSlot::Constant, Some(MaterialParameterValue::Constant(value))) => {
            value
        }
        (
            SemanticMaterialValueSlot::RandomMinimum,
            Some(MaterialParameterValue::RandomRange { min, .. }),
        ) => min,
        (
            SemanticMaterialValueSlot::RandomMaximum,
            Some(MaterialParameterValue::RandomRange { max, .. }),
        ) => max,
        _ => &control.fallback,
    };
    material_value_component(value, control.component)
}

fn updated_semantic_material_value(
    session: &EditorSession,
    control: &SemanticMaterialNumberControl,
    value: f32,
) -> Option<MaterialParameterValue> {
    let instance = session
        .effect
        .material_instances
        .iter()
        .find(|instance| instance.id == control.instance)?;
    match control.slot {
        SemanticMaterialValueSlot::Constant => {
            let mut updated = match instance.values.get(&control.parameter) {
                Some(MaterialParameterValue::Constant(value)) => value.clone(),
                _ => control.fallback.clone(),
            };
            set_material_value_component(&mut updated, control.component, value)?;
            Some(MaterialParameterValue::Constant(updated))
        }
        SemanticMaterialValueSlot::RandomMinimum | SemanticMaterialValueSlot::RandomMaximum => {
            let MaterialParameterValue::RandomRange { min, max, domain } =
                instance.values.get(&control.parameter)?
            else {
                return None;
            };
            let mut min = min.clone();
            let mut max = max.clone();
            let target = if control.slot == SemanticMaterialValueSlot::RandomMinimum {
                &mut min
            } else {
                &mut max
            };
            set_material_value_component(target, control.component, value)?;
            Some(MaterialParameterValue::RandomRange {
                min,
                max,
                domain: *domain,
            })
        }
    }
}

fn material_value_component(value: &MaterialValue, component: u8) -> Option<f32> {
    match value {
        MaterialValue::Float(value) if component == 0 => Some(*value),
        MaterialValue::Vec2(value) => value.get(component as usize).copied(),
        MaterialValue::Vec3(value) => value.get(component as usize).copied(),
        MaterialValue::Vec4(value) | MaterialValue::ColorSrgb(value) => {
            value.get(component as usize).copied()
        }
        MaterialValue::Texture2D(_) | MaterialValue::Bool(_) | MaterialValue::Float(_) => None,
    }
}

fn set_material_value_component(
    target: &mut MaterialValue,
    component: u8,
    value: f32,
) -> Option<()> {
    match target {
        MaterialValue::Float(target) if component == 0 => *target = value,
        MaterialValue::Vec2(target) => *target.get_mut(component as usize)? = value,
        MaterialValue::Vec3(target) => *target.get_mut(component as usize)? = value,
        MaterialValue::Vec4(target) | MaterialValue::ColorSrgb(target) => {
            *target.get_mut(component as usize)? = value;
        }
        MaterialValue::Texture2D(_) | MaterialValue::Bool(_) | MaterialValue::Float(_) => {
            return None;
        }
    }
    Some(())
}

pub(super) fn renderer_number_input_value(
    session: &EditorSession,
    control: RendererNumberControl,
) -> Option<f32> {
    let renderer_id = match control {
        RendererNumberControl::Softness(renderer)
        | RendererNumberControl::RibbonWidth(renderer)
        | RendererNumberControl::RibbonStrands(renderer)
        | RendererNumberControl::Trail(renderer, _)
        | RendererNumberControl::Beam(renderer, _)
        | RendererNumberControl::Uv(renderer, _)
        | RendererNumberControl::FlipbookFrameRate(renderer) => renderer,
    };
    let renderer = session
        .selected_layer()?
        .renderers
        .iter()
        .find(|renderer| renderer.id == renderer_id)?;
    match control {
        RendererNumberControl::Beam(_, field) => match renderer.properties {
            RendererProperties::Beam {
                mut start,
                mut end,
                mut width,
            } => Some(*field.component(&mut start, &mut end, &mut width)),
            _ => None,
        },
        RendererNumberControl::Trail(_, field) => match renderer.properties {
            RendererProperties::Trail {
                width,
                sample_interval,
                lifetime,
                max_points,
                max_trails,
                sample_distance,
                curve_tolerance,
                tile_length,
                ..
            } => Some(match field {
                TrailField::Width => width,
                TrailField::Interval => sample_interval,
                TrailField::Distance => sample_distance,
                TrailField::Tolerance => curve_tolerance,
                TrailField::TileLength => tile_length,
                TrailField::Lifetime => lifetime,
                TrailField::Points => max_points as f32,
                TrailField::Capacity => {
                    (if max_trails == 0 {
                        session.selected_layer()?.max_particles
                    } else {
                        max_trails
                    }) as f32
                }
            }),
            _ => None,
        },
        RendererNumberControl::RibbonWidth(_) => match renderer.properties {
            RendererProperties::Ribbon { width, .. } => Some(width),
            _ => None,
        },
        RendererNumberControl::RibbonStrands(_) => match renderer.properties {
            RendererProperties::Ribbon { strand_count, .. } => Some(strand_count as f32),
            _ => None,
        },
        RendererNumberControl::Softness(_) => {
            let material = session
                .effect
                .materials
                .iter()
                .find(|material| material.id == renderer.material)?;
            let MaterialProperties::Sprite { softness, .. } = &material.properties;
            match softness {
                MaterialInput::Constant(value) => Some(*value),
                MaterialInput::Parameter(_) => None,
            }
        }
        RendererNumberControl::Uv(_, component) => {
            let material = session
                .effect
                .materials
                .iter()
                .find(|material| material.id == renderer.material)?;
            let MaterialProperties::Sprite { uv, .. } = &material.properties;
            match component {
                0 => Some(uv.min[0]),
                1 => Some(uv.min[1]),
                2 => Some(uv.max[0]),
                3 => Some(uv.max[1]),
                _ => None,
            }
        }
        RendererNumberControl::FlipbookFrameRate(_) => {
            let RendererProperties::Flipbook { flipbook, .. } = renderer.properties else {
                return None;
            };
            session
                .effect
                .flipbooks
                .iter()
                .find(|definition| definition.id == flipbook)
                .filter(|definition| definition.frame_durations.is_empty())
                .map(|definition| definition.frame_rate)
        }
    }
}

pub(super) fn renderer_number_step(control: RendererNumberControl) -> f32 {
    match control {
        RendererNumberControl::Trail(_, field) => field.step(),
        RendererNumberControl::Softness(_)
        | RendererNumberControl::RibbonWidth(_)
        | RendererNumberControl::Beam(_, _) => 0.1,
        RendererNumberControl::Uv(_, _) => 0.05,
        RendererNumberControl::FlipbookFrameRate(_) | RendererNumberControl::RibbonStrands(_) => {
            1.0
        }
    }
}

pub(super) fn normalize_renderer_uv_scrub_value(
    session: &EditorSession,
    renderer: RendererId,
    component: u8,
    value: f32,
) -> f32 {
    let Some(selected_layer) = session.selected_layer() else {
        return value;
    };
    let Some(material) = selected_layer
        .renderers
        .iter()
        .find(|candidate| candidate.id == renderer)
        .and_then(|renderer| {
            session
                .effect
                .materials
                .iter()
                .find(|material| material.id == renderer.material)
        })
    else {
        return value.clamp(0.0, 1.0);
    };
    let MaterialProperties::Sprite { uv, .. } = &material.properties;
    match component {
        0 => value.clamp(0.0, uv.max[0]),
        1 => value.clamp(0.0, uv.max[1]),
        2 => value.clamp(uv.min[0], 1.0),
        3 => value.clamp(uv.min[1], 1.0),
        _ => value.clamp(0.0, 1.0),
    }
}

fn trail_end_cap_command(
    session: &EditorSession,
    id: RendererId,
    value: aestra_core::TrailEndCap,
) -> Option<EffectCommand> {
    let renderer = session
        .selected_layer()?
        .renderers
        .iter()
        .find(|r| r.id == id)?;
    let mut properties = renderer.properties.clone();
    let RendererProperties::Trail { end_cap, .. } = &mut properties else {
        return None;
    };
    *end_cap = value;
    Some(EffectCommand::SetRendererProperties {
        emitter: session.selected_layer()?.id,
        renderer: id,
        properties,
    })
}

fn trail_uv_command(
    session: &EditorSession,
    id: RendererId,
    value: aestra_core::TrailUvMode,
) -> Option<EffectCommand> {
    let renderer = session
        .selected_layer()?
        .renderers
        .iter()
        .find(|r| r.id == id)?;
    let mut properties = renderer.properties.clone();
    let RendererProperties::Trail { uv_mode, .. } = &mut properties else {
        return None;
    };
    *uv_mode = value;
    Some(EffectCommand::SetRendererProperties {
        emitter: session.selected_layer()?.id,
        renderer: id,
        properties,
    })
}

fn trail_sampling_command(
    session: &EditorSession,
    id: RendererId,
    value: aestra_core::TrailSamplingMode,
) -> Option<EffectCommand> {
    let renderer = session
        .selected_layer()?
        .renderers
        .iter()
        .find(|r| r.id == id)?;
    let mut properties = renderer.properties.clone();
    let RendererProperties::Trail { sampling, .. } = &mut properties else {
        return None;
    };
    *sampling = value;
    Some(EffectCommand::SetRendererProperties {
        emitter: session.selected_layer()?.id,
        renderer: id,
        properties,
    })
}

pub(super) fn renderer_numeric_scrub_command(
    session: &EditorSession,
    control: RendererNumberControl,
    value: f32,
) -> Option<EffectCommand> {
    let renderer_id = match control {
        RendererNumberControl::Softness(id)
        | RendererNumberControl::RibbonWidth(id)
        | RendererNumberControl::RibbonStrands(id)
        | RendererNumberControl::Trail(id, _)
        | RendererNumberControl::Beam(id, _)
        | RendererNumberControl::Uv(id, _)
        | RendererNumberControl::FlipbookFrameRate(id) => id,
    };
    let renderer = session
        .selected_layer()?
        .renderers
        .iter()
        .find(|renderer| renderer.id == renderer_id)?;
    match control {
        RendererNumberControl::Beam(_, field) => {
            if !value.is_finite() {
                return None;
            }
            let mut properties = renderer.properties.clone();
            let RendererProperties::Beam { start, end, width } = &mut properties else {
                return None;
            };
            *field.component(start, end, width) = field.clamp(value);
            Some(EffectCommand::SetRendererProperties {
                emitter: session.selected_layer()?.id,
                renderer: renderer.id,
                properties,
            })
        }
        RendererNumberControl::Trail(_, field) => {
            if !value.is_finite() {
                return None;
            }
            let mut properties = renderer.properties.clone();
            let RendererProperties::Trail {
                width,
                sample_interval,
                lifetime,
                max_points,
                max_trails,
                sample_distance,
                curve_tolerance,
                tile_length,
                ..
            } = &mut properties
            else {
                return None;
            };
            let value = field.clamp(value);
            match field {
                TrailField::Width => *width = value,
                TrailField::Interval => *sample_interval = value,
                TrailField::Distance => *sample_distance = value,
                TrailField::Tolerance => *curve_tolerance = value,
                TrailField::TileLength => *tile_length = value,
                TrailField::Lifetime => *lifetime = value,
                TrailField::Points => *max_points = value as u32,
                TrailField::Capacity => {
                    *max_trails = (value as u32).max(session.selected_layer()?.max_particles)
                }
            }
            Some(EffectCommand::SetRendererProperties {
                emitter: session.selected_layer()?.id,
                renderer: renderer.id,
                properties,
            })
        }
        RendererNumberControl::RibbonWidth(_) | RendererNumberControl::RibbonStrands(_) => {
            if !value.is_finite()
                || !matches!(renderer.properties, RendererProperties::Ribbon { .. })
            {
                return None;
            }
            let mut properties = renderer.properties.clone();
            let RendererProperties::Ribbon {
                width,
                strand_count,
            } = &mut properties
            else {
                return None;
            };
            match control {
                RendererNumberControl::RibbonWidth(_) => *width = value.max(0.001),
                RendererNumberControl::RibbonStrands(_) => {
                    *strand_count = value.round().clamp(1.0, 256.0) as u32
                }
                _ => unreachable!(),
            }
            Some(EffectCommand::SetRendererProperties {
                emitter: session.selected_layer()?.id,
                renderer: renderer.id,
                properties,
            })
        }
        RendererNumberControl::Softness(_) | RendererNumberControl::Uv(_, _) => {
            let mut material = session
                .effect
                .materials
                .iter()
                .find(|material| material.id == renderer.material)?
                .clone();
            let MaterialProperties::Sprite { softness, uv, .. } = &mut material.properties;
            match control {
                RendererNumberControl::Softness(_) => {
                    let MaterialInput::Constant(current) = softness else {
                        return None;
                    };
                    *current = value.max(0.0);
                }
                RendererNumberControl::Uv(_, component) => match component {
                    0 => uv.min[0] = value.clamp(0.0, uv.max[0]),
                    1 => uv.min[1] = value.clamp(0.0, uv.max[1]),
                    2 => uv.max[0] = value.clamp(uv.min[0], 1.0),
                    3 => uv.max[1] = value.clamp(uv.min[1], 1.0),
                    _ => return None,
                },
                RendererNumberControl::FlipbookFrameRate(_)
                | RendererNumberControl::Trail(_, _)
                | RendererNumberControl::Beam(_, _)
                | RendererNumberControl::RibbonWidth(_)
                | RendererNumberControl::RibbonStrands(_) => unreachable!(),
            }
            Some(EffectCommand::SetMaterial {
                id: material.id,
                material,
            })
        }
        RendererNumberControl::FlipbookFrameRate(_) => {
            let RendererProperties::Flipbook { flipbook, .. } = renderer.properties else {
                return None;
            };
            let mut definition = session
                .effect
                .flipbooks
                .iter()
                .find(|definition| definition.id == flipbook)?
                .clone();
            if !definition.frame_durations.is_empty() {
                return None;
            }
            definition.frame_rate = value.clamp(1.0, 120.0);
            Some(EffectCommand::SetFlipbook {
                id: flipbook,
                flipbook: definition,
            })
        }
    }
}

pub(super) fn handle_renderer_enabled_change(
    change: On<ValueChange<bool>>,
    controls: Query<&RendererEnabledControl>,
    mut commands: Commands,
    mut session: ResMut<EditorSession>,
) {
    let Some(selected_layer) = session.selected_layer() else {
        return;
    };
    if !change.is_final {
        return;
    }
    let Ok(control) = controls.get(change.source) else {
        return;
    };
    if change.value {
        commands.entity(change.source).insert(Checked);
    } else {
        commands.entity(change.source).remove::<Checked>();
    }
    let enabled = selected_layer
        .renderers
        .iter()
        .find(|renderer| renderer.id == control.0)
        .map(|renderer| renderer.enabled);
    if enabled.is_some_and(|enabled| enabled != change.value) {
        session.toggle_renderer(control.0);
    }
}

pub(super) fn handle_renderer_scalar_change(
    change: On<ValueChange<f32>>,
    controls: Query<&RendererNumberControl>,
    mut session: ResMut<EditorSession>,
) {
    if !change.value.is_finite() {
        return;
    }
    let Ok(control) = controls.get(change.source) else {
        return;
    };
    if !change.is_final {
        if let Some(command) = renderer_numeric_scrub_command(&session, *control, change.value) {
            session
                .preview_interaction(EffectTransaction::single("Preview renderer value", command));
        }
        return;
    }
    if renderer_number_input_value(&session, *control)
        .is_some_and(|current| (change.value - current).abs() <= f32::EPSILON)
    {
        session.restore_interaction_preview();
        return;
    }
    match *control {
        RendererNumberControl::RibbonWidth(_)
        | RendererNumberControl::RibbonStrands(_)
        | RendererNumberControl::Trail(_, _)
        | RendererNumberControl::Beam(_, _) => {
            if let Some(command) = renderer_numeric_scrub_command(&session, *control, change.value)
            {
                session.execute_transaction(
                    EffectTransaction::single("Changed strip renderer", command),
                    false,
                );
            }
        }
        RendererNumberControl::Softness(renderer) => {
            session.set_renderer_softness(renderer, change.value)
        }
        RendererNumberControl::Uv(renderer, component) => {
            session.set_renderer_uv(renderer, component, change.value)
        }
        RendererNumberControl::FlipbookFrameRate(renderer) => {
            session.set_flipbook_frame_rate(renderer, change.value)
        }
    }
}

pub(super) fn handle_renderer_toggle_change(
    change: On<ValueChange<bool>>,
    controls: Query<&RendererToggleControl>,
    mut commands: Commands,
    mut session: ResMut<EditorSession>,
) {
    let Some(selected_layer) = session.selected_layer() else {
        return;
    };
    let Ok(control) = controls.get(change.source) else {
        return;
    };
    if change.value {
        commands.entity(change.source).insert(Checked);
    } else {
        commands.entity(change.source).remove::<Checked>();
    }
    match *control {
        RendererToggleControl::FlipbookLooping(renderer_id) => {
            let current = selected_layer
                .renderers
                .iter()
                .find(|renderer| renderer.id == renderer_id)
                .and_then(|renderer| match renderer.properties {
                    RendererProperties::Flipbook { flipbook, .. } => session
                        .effect
                        .flipbooks
                        .iter()
                        .find(|definition| definition.id == flipbook)
                        .map(|definition| definition.looping),
                    _ => None,
                });
            if current.is_some_and(|current| current != change.value) {
                session.toggle_flipbook_looping(renderer_id);
            }
        }
        RendererToggleControl::FlipbookRandomStart(renderer_id) => {
            let current = selected_layer
                .renderers
                .iter()
                .find(|renderer| renderer.id == renderer_id)
                .and_then(|renderer| match renderer.properties {
                    RendererProperties::Flipbook { random_start, .. } => Some(random_start),
                    _ => None,
                });
            if current.is_some_and(|current| current != change.value) {
                session.toggle_flipbook_random_start(renderer_id);
            }
        }
    }
}

pub(super) fn properties_renderer_card_memory(
    renderer: &aestra_core::RendererInstance,
) -> RememberedPanelCard {
    RememberedPanelCard::new(properties_renderer_key(renderer), false)
}

pub(super) fn properties_renderer_key(renderer: &aestra_core::RendererInstance) -> String {
    match renderer.properties {
        RendererProperties::Ribbon { .. } => "renderer/ribbon",
        RendererProperties::Trail { .. } => "renderer/trail",
        RendererProperties::Beam { .. } => "renderer/beam",
        RendererProperties::Sprite => "renderer/sprite",
        RendererProperties::Flipbook { .. } => "renderer/flipbook",
        RendererProperties::Mesh { .. } => "renderer/mesh",
        _ => "renderer/unknown",
    }
    .into()
}

fn spawn_renderer_scalar_control(
    parent: &mut ChildSpawnerCommands,
    title: &str,
    unit: Option<&str>,
    control: RendererNumberControl,
    session: &EditorSession,
) {
    let scrubbable = renderer_scrubbable_number(session, control);
    let bounded_slider = renderer_number_input_value(session, control).and_then(|value| {
        let (min, max, step) = match control {
            RendererNumberControl::Uv(_, _) => (0.0, 1.0, renderer_number_step(control)),
            RendererNumberControl::FlipbookFrameRate(_) => (1.0, 120.0, 1.0),
            RendererNumberControl::Softness(_)
            | RendererNumberControl::RibbonWidth(_)
            | RendererNumberControl::RibbonStrands(_)
            | RendererNumberControl::Trail(_, _)
            | RendererNumberControl::Beam(_, _) => {
                return None;
            }
        };
        SliderRowProps::new(value, min, max, step)
    });
    parent
        .spawn(Node {
            width: Val::Percent(100.0),
            min_height: Val::Px(27.0),
            align_items: AlignItems::Center,
            column_gap: Val::Px(6.0),
            ..default()
        })
        .with_children(|row| {
            spawn_property_label(row, title);
            if let Some(props) = bounded_slider {
                row.spawn(Node {
                    flex_grow: 1.0,
                    min_width: Val::Px(0.0),
                    ..default()
                })
                .with_children(|controls| {
                    spawn_slider_input_pair(
                        controls,
                        props,
                        (
                            RendererSliderControl(control),
                            AccessibleLabel(title.to_owned()),
                        ),
                        (control, scrubbable, AccessibleLabel(title.to_owned())),
                    );
                });
            } else {
                row.spawn(Node {
                    flex_grow: 1.0,
                    ..default()
                });
                row.spawn(Node {
                    width: Val::Px(112.0),
                    ..default()
                })
                .with_children(|input| {
                    input
                        .spawn_empty()
                        .apply_scene(ui_shell::feathers_scalar_input())
                        .insert((control, scrubbable, AccessibleLabel(title.to_owned())));
                });
            }
            if let Some(unit) = unit {
                row.spawn_empty().apply_scene(label_dim(unit.to_owned()));
            }
        });
}

fn renderer_scrubbable_number(
    session: &EditorSession,
    control: RendererNumberControl,
) -> crate::feathers::number_input::ScrubbableNumber {
    use crate::feathers::number_input::ScrubbableNumber;

    let value = renderer_number_input_value(session, control).unwrap_or(match control {
        RendererNumberControl::Trail(_, field) => field.bounds().0,
        RendererNumberControl::Beam(_, BeamField::Width) => 1.0,
        RendererNumberControl::Beam(_, _) => 0.0,
        RendererNumberControl::FlipbookFrameRate(_)
        | RendererNumberControl::RibbonWidth(_)
        | RendererNumberControl::RibbonStrands(_) => 1.0,
        RendererNumberControl::Softness(_) | RendererNumberControl::Uv(_, _) => 0.0,
    });
    let (min, max) = match control {
        RendererNumberControl::Trail(_, TrailField::Capacity) => (
            session
                .selected_layer()
                .map_or(1.0, |emitter| emitter.max_particles as f32),
            u32::MAX as f32,
        ),
        RendererNumberControl::Trail(_, field) => field.bounds(),
        RendererNumberControl::Beam(_, field) => field.bounds(),
        RendererNumberControl::Softness(_) => (0.0, f32::MAX),
        RendererNumberControl::RibbonWidth(_) => (0.001, f32::MAX),
        RendererNumberControl::RibbonStrands(_) => (1.0, 256.0),
        RendererNumberControl::Uv(renderer, 0) => (
            0.0,
            renderer_number_input_value(session, RendererNumberControl::Uv(renderer, 2))
                .unwrap_or(1.0),
        ),
        RendererNumberControl::Uv(renderer, 1) => (
            0.0,
            renderer_number_input_value(session, RendererNumberControl::Uv(renderer, 3))
                .unwrap_or(1.0),
        ),
        RendererNumberControl::Uv(renderer, 2) => (
            renderer_number_input_value(session, RendererNumberControl::Uv(renderer, 0))
                .unwrap_or(0.0),
            1.0,
        ),
        RendererNumberControl::Uv(renderer, 3) => (
            renderer_number_input_value(session, RendererNumberControl::Uv(renderer, 1))
                .unwrap_or(0.0),
            1.0,
        ),
        RendererNumberControl::Uv(_, _) => (0.0, 1.0),
        RendererNumberControl::FlipbookFrameRate(_) => (1.0, 120.0),
    };
    ScrubbableNumber::new(value, min, max, renderer_number_step(control))
}

fn spawn_renderer_toggle_control(
    parent: &mut ChildSpawnerCommands,
    title: &str,
    enabled: bool,
    control: RendererToggleControl,
) {
    parent
        .spawn(Node {
            width: Val::Percent(100.0),
            min_height: Val::Px(27.0),
            align_items: AlignItems::Center,
            column_gap: Val::Px(6.0),
            ..default()
        })
        .with_children(|row| {
            spawn_property_label(row, title);
            row.spawn(Node {
                flex_grow: 1.0,
                ..default()
            });
            let mut checkbox = row.spawn_empty();
            checkbox
                .apply_scene(ui_shell::feathers_checkbox())
                .insert((control, AccessibleLabel(title.to_owned())));
            if enabled {
                checkbox.insert(Checked);
            }
        });
}

fn spawn_semantic_material_controls(
    parent: &mut ChildSpawnerCommands,
    renderer: &aestra_core::RendererInstance,
    session: &EditorSession,
    catalog: &ProjectEffectCatalog,
    inspector: &MaterialStackInspectorState,
    asset_server: &AssetServer,
    localizer: &Localizer,
) -> Result<bool, String> {
    let Some(instance) = session
        .effect
        .material_instances
        .iter()
        .find(|instance| instance.id == renderer.material)
    else {
        return Ok(false);
    };
    let programs = catalog.material_programs_for_effect(&session.effect)?;
    let program = programs
        .iter()
        .find(|program| program.id == instance.program.id())
        .ok_or_else(|| format!("material program {} is unavailable", instance.program.id()))?;
    let controls = MaterialCompiler
        .reflect_controls(program, Some(instance))
        .map_err(|error| error.to_string())?;
    let stack = MaterialCompiler
        .project_stack(program)
        .map_err(|error| error.to_string())?;

    super::asset_picker::row(
        parent,
        super::asset_drop::DropTarget::Material(super::asset_drop::RendererDropTarget {
            effect: session.effect.id,
            renderer: renderer.id,
        }),
        "Material",
        &controls.name,
    );
    if matches!(
        instance.program,
        aestra_core::material::MaterialProgramRef::Project(_)
    ) {
        let state = if catalog.material_drafts.programs.contains_key(&program.id) {
            "save-state-unsaved"
        } else {
            "save-state-saved"
        };
        spawn_properties_read_only_control(
            parent,
            &localizer.text("save-shared-material"),
            &localizer.text(state),
        );
    }
    spawn_semantic_material_stack(parent, program, &stack, inspector, catalog);
    for descriptor in &controls.parameters {
        spawn_semantic_material_parameter(parent, descriptor, instance.id, session, asset_server);
    }
    spawn_semantic_material_render_state_controls(
        parent,
        instance.id,
        &controls.render_state_policy,
        controls.current_render_state,
    );
    Ok(true)
}

fn spawn_semantic_material_stack(
    parent: &mut ChildSpawnerCommands,
    program: &aestra_core::material::MaterialProgram,
    projection: &MaterialStackProjection,
    inspector: &MaterialStackInspectorState,
    project_catalog: &ProjectEffectCatalog,
) {
    match projection {
        MaterialStackProjection::Stack { entries } if entries.is_empty() => {
            spawn_properties_read_only_control(parent, "Stack", "No semantic modifiers");
        }
        MaterialStackProjection::Stack { entries } => {
            spawn_properties_read_only_control(parent, "Material Stack", "Semantic modifiers");
            let preset_catalog = project_catalog
                .material_preset_catalog()
                .unwrap_or_else(|_| MaterialCompiler.material_preset_catalog());
            let preset_targets = MaterialCompiler
                .stack_preset_targets_with_catalog(program, &preset_catalog)
                .unwrap_or_default();
            let preset_options = material_stack_preset_options(
                program.id,
                entries,
                &preset_targets,
                &preset_catalog,
            );
            if !preset_options.is_empty() {
                spawn_material_preset_combo_row(parent, &preset_options);
            }
            let insert_targets = MaterialCompiler
                .stack_insert_targets(program)
                .unwrap_or_default();
            let insert_options =
                material_stack_insert_options(program.id, entries, &insert_targets);
            if !insert_options.is_empty() {
                spawn_properties_combo_row(
                    parent,
                    "Add",
                    "Modifier",
                    &insert_options,
                    Some("Insert a compatible semantic modifier at a valid stack position."),
                );
            }
            for (index, entry) in entries.iter().enumerate() {
                let targets = MaterialCompiler
                    .stack_move_targets(program, entry.expression)
                    .unwrap_or_default();
                let options = material_stack_modifier_options(program, entries, index, &targets);
                let current = if entry.enabled {
                    entry.kind.display_name().to_owned()
                } else {
                    format!("{} (Disabled)", entry.kind.display_name())
                };
                if options.is_empty() {
                    spawn_properties_read_only_control(parent, "Modifier", &current);
                } else {
                    spawn_properties_combo_row(
                        parent,
                        "Modifier",
                        &current,
                        &options,
                        Some("Enable, disable, remove, or move this semantic modifier."),
                    );
                }
                if inspector.selected == Some((program.id, entry.expression)) {
                    spawn_material_stack_modifier_inspector(parent, program, entry);
                }
            }
        }
        MaterialStackProjection::Advanced { reason } => {
            spawn_properties_read_only_control(parent, "Material Stack", reason.display_name());
        }
    }
}

struct MaterialPresetOption {
    label: String,
    category: MaterialPresetCategory,
    name: String,
    description: String,
    position: String,
    preset: MaterialPresetId,
    action: PropertiesAction,
}

fn material_stack_preset_options(
    program: MaterialProgramId,
    entries: &[MaterialStackEntry],
    targets: &[MaterialStackPresetTarget],
    catalog: &aestra_compiler::MaterialPresetCatalog,
) -> Vec<MaterialPresetOption> {
    let mut options = targets
        .iter()
        .filter_map(|target| {
            let preset = catalog.get(target.preset)?;
            let position = target.index.checked_sub(1).map_or_else(
                || "First".to_owned(),
                |index| format!("After {}", entries[index].kind.display_name()),
            );
            Some(MaterialPresetOption {
                label: format!(
                    "{} · {} · {position}",
                    preset.category.display_name(),
                    preset.display_name
                ),
                category: preset.category,
                name: preset.display_name.clone(),
                description: preset.description.clone(),
                position,
                preset: preset.id,
                action: PropertiesAction::InsertSemanticMaterialPreset {
                    program,
                    preset: target.preset,
                    placement: material_stack_insertion_point(entries, target.index),
                },
            })
        })
        .collect::<Vec<_>>();
    options.sort_by(|left, right| {
        (left.category, left.name.as_str(), left.position.as_str()).cmp(&(
            right.category,
            right.name.as_str(),
            right.position.as_str(),
        ))
    });
    options
}

fn spawn_material_preset_combo_row(
    parent: &mut ChildSpawnerCommands,
    options: &[MaterialPresetOption],
) {
    parent
        .spawn((
            Node {
                width: Val::Percent(100.0),
                min_height: Val::Px(27.0),
                align_items: AlignItems::Center,
                column_gap: Val::Px(6.0),
                ..default()
            },
            EditorTooltip::description(
                "Insert a previewed material recipe as one undoable semantic edit.",
            ),
        ))
        .with_children(|row| {
            spawn_property_label(row, "Preset");
            row.spawn(Node {
                flex_grow: 1.0,
                ..default()
            });
            row.spawn(Node {
                width: Val::Px(150.0),
                min_width: Val::Px(112.0),
                ..default()
            })
            .with_children(|wrapper| {
                wrapper
                    .spawn_empty()
                    .apply_scene(ui_shell::feathers_menu())
                    .with_children(|menu| {
                        menu.spawn_empty()
                            .apply_scene(ui_shell::feathers_menu_button())
                            .insert((
                                AccessibleLabel("Material preset".into()),
                                Node {
                                    width: Val::Percent(100.0),
                                    height: Val::Px(28.0),
                                    align_items: AlignItems::Center,
                                    padding: UiRect::horizontal(Val::Px(8.0)),
                                    ..default()
                                },
                            ))
                            .with_children(|button| {
                                button.spawn((
                                    Text::new("Choose"),
                                    ThemedText,
                                    Pickable::IGNORE,
                                    Node {
                                        flex_grow: 1.0,
                                        ..default()
                                    },
                                ));
                                button
                                    .spawn_empty()
                                    .apply_scene(bevy::feathers::display::icon(
                                        bevy::feathers::constants::icons::CHEVRON_DOWN,
                                    ))
                                    .insert(Pickable::IGNORE);
                            });
                        menu.spawn_empty()
                            .apply_scene(ui_shell::feathers_menu_popup())
                            .insert(OverrideClip)
                            .with_children(|popup| {
                                let mut category = None;
                                for option in options {
                                    if category != Some(option.category) {
                                        category = Some(option.category);
                                        popup.spawn((
                                            Text::new(option.category.display_name()),
                                            TextFont {
                                                font_size: FontSize::Px(8.0),
                                                ..default()
                                            },
                                            TextColor(theme::ACCENT),
                                            Node {
                                                padding: UiRect::axes(Val::Px(10.0), Val::Px(5.0)),
                                                ..default()
                                            },
                                            Pickable::IGNORE,
                                        ));
                                    }
                                    popup
                                        .spawn_empty()
                                        .apply_scene(ui_shell::feathers_menu_item())
                                        .insert((
                                            Interaction::None,
                                            option.action,
                                            FeathersActionButton,
                                            AccessibleLabel(option.label.clone()),
                                            Node {
                                                min_width: Val::Px(292.0),
                                                min_height: Val::Px(58.0),
                                                padding: UiRect::all(Val::Px(6.0)),
                                                align_items: AlignItems::Center,
                                                column_gap: Val::Px(8.0),
                                                ..default()
                                            },
                                            EditorTooltip::titled(
                                                option.name.clone(),
                                                option.description.clone(),
                                            ),
                                        ))
                                        .with_children(|item| {
                                            spawn_material_preset_preview(
                                                item,
                                                option.preset,
                                                44.0,
                                            );
                                            item.spawn((
                                                Node {
                                                    min_width: Val::Px(0.0),
                                                    flex_grow: 1.0,
                                                    flex_direction: FlexDirection::Column,
                                                    row_gap: Val::Px(3.0),
                                                    ..default()
                                                },
                                                Pickable::IGNORE,
                                            ))
                                            .with_children(|labels| {
                                                labels.spawn((
                                                    Text::new(option.name.clone()),
                                                    TextFont {
                                                        font_size: FontSize::Px(10.0),
                                                        ..default()
                                                    },
                                                    TextColor(theme::TEXT),
                                                    Pickable::IGNORE,
                                                ));
                                                labels.spawn((
                                                    Text::new(option.position.clone()),
                                                    TextFont {
                                                        font_size: FontSize::Px(8.0),
                                                        ..default()
                                                    },
                                                    TextColor(theme::TEXT_FAINT),
                                                    Pickable::IGNORE,
                                                ));
                                            });
                                        });
                                }
                            });
                    });
            });
        });
}

fn material_stack_insert_options(
    program: MaterialProgramId,
    entries: &[MaterialStackEntry],
    targets: &[MaterialStackInsertTarget],
) -> Vec<ComboOption<PropertiesAction>> {
    targets
        .iter()
        .map(|target| {
            let position = target.index.checked_sub(1).map_or_else(
                || "First".to_owned(),
                |index| format!("After {}", entries[index].kind.display_name()),
            );
            ComboOption {
                label: format!("{} · {position}", target.kind.display_name()),
                selected: false,
                action: PropertiesAction::InsertSemanticMaterialModifier {
                    program,
                    kind: target.kind,
                    placement: material_stack_insertion_point(entries, target.index),
                },
            }
        })
        .collect()
}

fn material_stack_insertion_point(
    entries: &[MaterialStackEntry],
    target_index: usize,
) -> MaterialInsertionPoint {
    target_index
        .checked_sub(1)
        .map_or(MaterialInsertionPoint::Start, |anchor_index| {
            MaterialInsertionPoint::After(entries[anchor_index].expression)
        })
}

fn material_stack_modifier_options(
    program: &aestra_core::material::MaterialProgram,
    entries: &[MaterialStackEntry],
    from_index: usize,
    targets: &[MaterialStackMoveTarget],
) -> Vec<ComboOption<PropertiesAction>> {
    let entry = &entries[from_index];
    let mut options = vec![ComboOption {
        label: "Edit settings".to_owned(),
        selected: false,
        action: PropertiesAction::InspectSemanticMaterialModifier {
            program: program.id,
            expression: entry.expression,
        },
    }];
    if MaterialCompiler
        .plan_stack_set_enabled(program, entry.expression, !entry.enabled)
        .is_ok()
    {
        options.push(ComboOption {
            label: if entry.enabled { "Disable" } else { "Enable" }.to_owned(),
            selected: false,
            action: PropertiesAction::SetSemanticMaterialModifierEnabled {
                program: program.id,
                expression: entry.expression,
                enabled: !entry.enabled,
            },
        });
    }
    options.extend(targets.iter().filter_map(|target| {
        let anchor = entries.get(target.index)?.kind.display_name();
        let label = if target.index < from_index {
            format!("Before {anchor}")
        } else {
            format!("After {anchor}")
        };
        Some(ComboOption {
            label,
            selected: false,
            action: PropertiesAction::MoveSemanticMaterialModifier {
                program: program.id,
                expression: entry.expression,
                target_index: target.index,
            },
        })
    }));
    if MaterialCompiler
        .plan_stack_remove(program, entry.expression)
        .is_ok()
    {
        options.push(ComboOption {
            label: "Remove".to_owned(),
            selected: false,
            action: PropertiesAction::RemoveSemanticMaterialModifier {
                program: program.id,
                expression: entry.expression,
            },
        });
    }
    options
}

fn spawn_material_stack_modifier_inspector(
    parent: &mut ChildSpawnerCommands,
    program: &aestra_core::material::MaterialProgram,
    entry: &MaterialStackEntry,
) {
    let properties = MaterialCompiler
        .stack_modifier_properties(program, entry.expression)
        .unwrap_or_default();
    parent
        .spawn((
            Node {
                width: Val::Percent(100.0),
                flex_direction: FlexDirection::Column,
                padding: UiRect::all(Val::Px(7.0)),
                row_gap: Val::Px(2.0),
                ..default()
            },
            BackgroundColor(theme::PANEL_DARK),
            BorderColor::all(theme::ACCENT_DIM),
        ))
        .with_children(|inspector| {
            inspector.spawn((
                Text::new(format!("{} Settings", entry.kind.display_name())),
                TextFont {
                    font_size: FontSize::Px(10.0),
                    ..default()
                },
                TextColor(theme::TEXT),
                Pickable::IGNORE,
            ));
            if properties.is_empty() {
                spawn_properties_read_only_control(inspector, "Settings", "No editable constants");
                return;
            }
            for descriptor in properties {
                spawn_material_stack_property(inspector, program.id, entry.expression, descriptor);
            }
        });
}

fn spawn_material_stack_property(
    parent: &mut ChildSpawnerCommands,
    program: MaterialProgramId,
    expression: MaterialExpressionId,
    descriptor: aestra_compiler::MaterialStackPropertyDescriptor,
) {
    let components: &[&str] = match &descriptor.value {
        MaterialValue::Float(_) => &[""],
        MaterialValue::Vec2(_) => &["X", "Y"],
        MaterialValue::Vec3(_) => &["X", "Y", "Z"],
        MaterialValue::Vec4(_) | MaterialValue::ColorSrgb(_) => &["X", "Y", "Z", "W"],
        MaterialValue::Bool(value) => {
            spawn_material_stack_property_toggle(
                parent,
                descriptor.name,
                MaterialStackPropertyToggleControl {
                    program,
                    expression,
                    property: descriptor.property,
                    value: *value,
                },
            );
            return;
        }
        MaterialValue::Texture2D(_) => {
            spawn_properties_read_only_control(parent, descriptor.name, "Texture source");
            return;
        }
    };
    for (component, suffix) in components.iter().enumerate() {
        let title = if suffix.is_empty() {
            descriptor.name.to_owned()
        } else {
            format!("{} {suffix}", descriptor.name)
        };
        spawn_material_stack_property_number(
            parent,
            &title,
            MaterialStackPropertyNumberControl {
                program,
                expression,
                property: descriptor.property,
                component: component as u8,
                value: descriptor.value.clone(),
            },
        );
    }
}

fn spawn_material_stack_property_number(
    parent: &mut ChildSpawnerCommands,
    title: &str,
    control: MaterialStackPropertyNumberControl,
) {
    let Some(scrubbable) = material_value_scrubbable_number(&control.value, control.component)
    else {
        return;
    };
    parent
        .spawn(Node {
            width: Val::Percent(100.0),
            min_height: Val::Px(27.0),
            align_items: AlignItems::Center,
            column_gap: Val::Px(6.0),
            ..default()
        })
        .with_children(|row| {
            spawn_property_label(row, title);
            row.spawn(Node {
                flex_grow: 1.0,
                ..default()
            });
            row.spawn(Node {
                width: Val::Px(112.0),
                ..default()
            })
            .with_children(|input| {
                input
                    .spawn_empty()
                    .apply_scene(ui_shell::feathers_scalar_input())
                    .insert((control, scrubbable, AccessibleLabel(title.to_owned())));
            });
        });
}

fn spawn_material_stack_property_toggle(
    parent: &mut ChildSpawnerCommands,
    title: &str,
    control: MaterialStackPropertyToggleControl,
) {
    parent
        .spawn(Node {
            width: Val::Percent(100.0),
            min_height: Val::Px(27.0),
            align_items: AlignItems::Center,
            ..default()
        })
        .with_children(|row| {
            spawn_property_label(row, title);
            row.spawn(Node {
                flex_grow: 1.0,
                ..default()
            });
            let mut checkbox = row.spawn_empty();
            checkbox
                .apply_scene(ui_shell::feathers_checkbox())
                .insert((control, AccessibleLabel(title.to_owned())));
            if control.value {
                checkbox.insert(Checked);
            }
        });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SemanticRenderStateField {
    Blend,
    DepthTest,
    DepthWrite,
    CullMode,
}

fn spawn_semantic_material_render_state_controls(
    parent: &mut ChildSpawnerCommands,
    instance: MaterialId,
    policy: &MaterialRenderStatePolicy,
    current: MaterialRenderState,
) {
    spawn_semantic_render_state_row(
        parent,
        "Blend",
        instance,
        current,
        semantic_render_state_candidates(policy, current, SemanticRenderStateField::Blend),
        semantic_blend_label,
        "Blend mode. Only transitions allowed by this material program are available.",
    );
    spawn_semantic_render_state_row(
        parent,
        "Depth Test",
        instance,
        current,
        semantic_render_state_candidates(policy, current, SemanticRenderStateField::DepthTest),
        semantic_depth_test_label,
        "Depth comparison. Only transitions allowed by this material program are available.",
    );
    spawn_semantic_render_state_row(
        parent,
        "Depth Write",
        instance,
        current,
        semantic_render_state_candidates(policy, current, SemanticRenderStateField::DepthWrite),
        semantic_depth_write_label,
        "Controls depth-buffer writes. Only transitions allowed by this material program are available.",
    );
    spawn_semantic_render_state_row(
        parent,
        "Cull Mode",
        instance,
        current,
        semantic_render_state_candidates(policy, current, SemanticRenderStateField::CullMode),
        semantic_cull_mode_label,
        "Face culling. Only transitions allowed by this material program are available.",
    );
}

fn spawn_semantic_render_state_row(
    parent: &mut ChildSpawnerCommands,
    title: &str,
    instance: MaterialId,
    current: MaterialRenderState,
    candidates: Vec<MaterialRenderState>,
    label: fn(MaterialRenderState) -> &'static str,
    description: &str,
) {
    let current_label = label(current);
    if candidates.len() <= 1 {
        spawn_properties_read_only_control(parent, title, current_label);
        return;
    }
    let options = candidates
        .into_iter()
        .map(|render_state| ComboOption {
            label: label(render_state).into(),
            selected: render_state == current,
            action: PropertiesAction::SetSemanticMaterialRenderState {
                instance,
                render_state,
            },
        })
        .collect::<Vec<_>>();
    spawn_properties_combo_row(parent, title, current_label, &options, Some(description));
}

fn semantic_render_state_candidates(
    policy: &MaterialRenderStatePolicy,
    current: MaterialRenderState,
    field: SemanticRenderStateField,
) -> Vec<MaterialRenderState> {
    policy
        .allowed
        .iter()
        .copied()
        .filter(|candidate| match field {
            SemanticRenderStateField::Blend => {
                candidate.depth_test == current.depth_test
                    && candidate.depth_write == current.depth_write
                    && candidate.cull_mode == current.cull_mode
            }
            SemanticRenderStateField::DepthTest => {
                candidate.blend == current.blend
                    && candidate.depth_write == current.depth_write
                    && candidate.cull_mode == current.cull_mode
            }
            SemanticRenderStateField::DepthWrite => {
                candidate.blend == current.blend
                    && candidate.depth_test == current.depth_test
                    && candidate.cull_mode == current.cull_mode
            }
            SemanticRenderStateField::CullMode => {
                candidate.blend == current.blend
                    && candidate.depth_test == current.depth_test
                    && candidate.depth_write == current.depth_write
            }
        })
        .collect()
}

fn semantic_blend_label(state: MaterialRenderState) -> &'static str {
    match state.blend {
        BlendMode::Alpha => "Alpha",
        BlendMode::Additive => "Additive",
        BlendMode::Multiply => "Multiply",
    }
}

fn semantic_depth_test_label(state: MaterialRenderState) -> &'static str {
    match state.depth_test {
        MaterialDepthTest::Disabled => "Disabled",
        MaterialDepthTest::Less => "Less",
        MaterialDepthTest::LessEqual => "Less or Equal",
        MaterialDepthTest::Always => "Always",
    }
}

fn semantic_depth_write_label(state: MaterialRenderState) -> &'static str {
    if state.depth_write {
        "Enabled"
    } else {
        "Disabled"
    }
}

fn semantic_cull_mode_label(state: MaterialRenderState) -> &'static str {
    match state.cull_mode {
        MaterialCullMode::None => "None",
        MaterialCullMode::Front => "Front",
        MaterialCullMode::Back => "Back",
    }
}

fn spawn_semantic_material_parameter(
    parent: &mut ChildSpawnerCommands,
    descriptor: &MaterialControlDescriptor,
    instance: MaterialId,
    session: &EditorSession,
    asset_server: &AssetServer,
) {
    let source = semantic_material_source_label(descriptor, session);
    spawn_semantic_material_source_row(
        parent,
        descriptor,
        instance,
        session,
        asset_server,
        &source,
    );
    if descriptor.control == MaterialControlKind::Texture {
        let value = match descriptor.current_value.as_ref() {
            Some(MaterialParameterValue::Constant(value)) => Some(value),
            _ => None,
        };
        spawn_semantic_material_texture(parent, instance, descriptor.id, value, session);
        return;
    }
    match descriptor.current_value.as_ref() {
        Some(MaterialParameterValue::Constant(value)) => match descriptor.control {
            MaterialControlKind::Number
            | MaterialControlKind::Vector2
            | MaterialControlKind::Vector3
            | MaterialControlKind::Vector4
            | MaterialControlKind::Color => {
                spawn_semantic_material_value_rows(
                    parent,
                    instance,
                    descriptor.id,
                    SemanticMaterialValueSlot::Constant,
                    value,
                    descriptor.control,
                    None,
                );
            }
            MaterialControlKind::Toggle => {
                if let MaterialValue::Bool(value) = value {
                    spawn_semantic_material_toggle(parent, instance, descriptor.id, *value);
                }
            }
            MaterialControlKind::Texture => {}
        },
        Some(MaterialParameterValue::RandomRange { min, max, .. }) => {
            spawn_semantic_material_value_rows(
                parent,
                instance,
                descriptor.id,
                SemanticMaterialValueSlot::RandomMinimum,
                min,
                descriptor.control,
                Some("Min"),
            );
            spawn_semantic_material_value_rows(
                parent,
                instance,
                descriptor.id,
                SemanticMaterialValueSlot::RandomMaximum,
                max,
                descriptor.control,
                Some("Max"),
            );
        }
        Some(
            MaterialParameterValue::EffectParameter(_)
            | MaterialParameterValue::EmitterParameter(_),
        )
        | None => {}
    }
}

fn semantic_material_source_label(
    descriptor: &MaterialControlDescriptor,
    session: &EditorSession,
) -> String {
    match descriptor.current_value.as_ref() {
        Some(MaterialParameterValue::Constant(_)) => {
            if descriptor.value_origin
                == aestra_compiler::MaterialControlValueOrigin::ProgramDefault
            {
                "Constant · program default".into()
            } else {
                "Constant".into()
            }
        }
        Some(MaterialParameterValue::EffectParameter(parameter)) => {
            format!("Effect · {}", semantic_parameter_name(session, *parameter))
        }
        Some(MaterialParameterValue::EmitterParameter(parameter)) => {
            format!("Emitter · {}", semantic_parameter_name(session, *parameter))
        }
        Some(MaterialParameterValue::RandomRange { .. }) => "Random range".into(),
        None => "Required · no value".into(),
    }
}

fn spawn_semantic_material_source_row(
    parent: &mut ChildSpawnerCommands,
    descriptor: &MaterialControlDescriptor,
    instance: MaterialId,
    session: &EditorSession,
    asset_server: &AssetServer,
    source_label: &str,
) {
    let current = semantic_material_source_choice(descriptor.current_value.as_ref());
    let mut options = Vec::new();
    if descriptor
        .supported_sources
        .contains(&MaterialControlSource::Constant)
        && semantic_material_constant_value(descriptor, session).is_some()
    {
        options.push(ComboOption {
            label: "Constant".into(),
            selected: current == Some(SemanticMaterialSourceChoice::Constant),
            action: PropertiesAction::SetSemanticMaterialSource {
                instance,
                parameter: descriptor.id,
                source: SemanticMaterialSourceChoice::Constant,
            },
        });
    }
    if descriptor
        .supported_sources
        .contains(&MaterialControlSource::RandomRange)
        && semantic_material_constant_value(descriptor, session).is_some()
    {
        options.push(ComboOption {
            label: "Random range".into(),
            selected: current == Some(SemanticMaterialSourceChoice::RandomRange),
            action: PropertiesAction::SetSemanticMaterialSource {
                instance,
                parameter: descriptor.id,
                source: SemanticMaterialSourceChoice::RandomRange,
            },
        });
    }
    for parameter in session.effect.parameters.iter().filter(|parameter| {
        parameter.exposed
            && descriptor
                .value_type
                .accepts_effect_value(&parameter.default)
    }) {
        if descriptor
            .supported_sources
            .contains(&MaterialControlSource::EffectParameter)
        {
            let choice = SemanticMaterialSourceChoice::EffectParameter(parameter.id);
            options.push(ComboOption {
                label: format!("Effect · {}", parameter.name),
                selected: current == Some(choice),
                action: PropertiesAction::SetSemanticMaterialSource {
                    instance,
                    parameter: descriptor.id,
                    source: choice,
                },
            });
        }
        if descriptor
            .supported_sources
            .contains(&MaterialControlSource::EmitterParameter)
        {
            let choice = SemanticMaterialSourceChoice::EmitterParameter(parameter.id);
            options.push(ComboOption {
                label: format!("Emitter · {}", parameter.name),
                selected: current == Some(choice),
                action: PropertiesAction::SetSemanticMaterialSource {
                    instance,
                    parameter: descriptor.id,
                    source: choice,
                },
            });
        }
    }
    let icon = if current == Some(SemanticMaterialSourceChoice::RandomRange) {
        "icons/random.svg"
    } else {
        "icons/source-constant.svg"
    };
    parent
        .spawn(Node {
            width: Val::Percent(100.0),
            min_height: Val::Px(28.0),
            align_items: AlignItems::Center,
            column_gap: Val::Px(6.0),
            ..default()
        })
        .with_children(|row| {
            spawn_property_label(row, &descriptor.name);
            row.spawn((
                Text::new(source_label.to_owned()),
                TextFont {
                    font_size: FontSize::Px(10.0),
                    ..default()
                },
                TextColor(theme::TEXT_MUTED),
                Node {
                    flex_grow: 1.0,
                    min_width: Val::Px(0.0),
                    ..default()
                },
                Pickable::IGNORE,
            ));
            spawn_icon_action_menu(
                row,
                asset_server,
                icon,
                &format!("Choose source for {}", descriptor.name),
                &format!("Current source: {source_label}"),
                &options,
            );
        });
}

fn semantic_material_source_choice(
    value: Option<&MaterialParameterValue>,
) -> Option<SemanticMaterialSourceChoice> {
    match value {
        Some(MaterialParameterValue::Constant(_)) => Some(SemanticMaterialSourceChoice::Constant),
        Some(MaterialParameterValue::RandomRange { .. }) => {
            Some(SemanticMaterialSourceChoice::RandomRange)
        }
        Some(MaterialParameterValue::EffectParameter(parameter)) => {
            Some(SemanticMaterialSourceChoice::EffectParameter(*parameter))
        }
        Some(MaterialParameterValue::EmitterParameter(parameter)) => {
            Some(SemanticMaterialSourceChoice::EmitterParameter(*parameter))
        }
        None => None,
    }
}

fn semantic_parameter_name(session: &EditorSession, parameter: ParameterId) -> String {
    session
        .effect
        .parameters
        .iter()
        .find(|candidate| candidate.id == parameter)
        .map_or_else(|| parameter.to_string(), |parameter| parameter.name.clone())
}

fn spawn_semantic_material_value_rows(
    parent: &mut ChildSpawnerCommands,
    instance: MaterialId,
    parameter: MaterialParameterId,
    slot: SemanticMaterialValueSlot,
    value: &MaterialValue,
    kind: MaterialControlKind,
    prefix: Option<&str>,
) {
    let labels: &[&str] = match kind {
        MaterialControlKind::Number => &["Value"],
        MaterialControlKind::Vector2 => &["X", "Y"],
        MaterialControlKind::Vector3 => &["X", "Y", "Z"],
        MaterialControlKind::Vector4 => &["X", "Y", "Z", "W"],
        MaterialControlKind::Color => &["R", "G", "B", "A"],
        MaterialControlKind::Texture | MaterialControlKind::Toggle => return,
    };
    for (component, label) in labels.iter().enumerate() {
        let label =
            prefix.map_or_else(|| (*label).to_owned(), |prefix| format!("{prefix} {label}"));
        spawn_semantic_material_number(
            parent,
            &label,
            SemanticMaterialNumberControl {
                instance,
                parameter,
                slot,
                component: component as u8,
                fallback: value.clone(),
            },
        );
    }
}

fn spawn_semantic_material_number(
    parent: &mut ChildSpawnerCommands,
    title: &str,
    control: SemanticMaterialNumberControl,
) {
    let Some(scrubbable) = material_value_scrubbable_number(&control.fallback, control.component)
    else {
        return;
    };
    parent
        .spawn(Node {
            width: Val::Percent(100.0),
            min_height: Val::Px(27.0),
            align_items: AlignItems::Center,
            column_gap: Val::Px(6.0),
            ..default()
        })
        .with_children(|row| {
            spawn_property_label(row, title);
            row.spawn(Node {
                flex_grow: 1.0,
                ..default()
            });
            row.spawn(Node {
                width: Val::Px(112.0),
                ..default()
            })
            .with_children(|input| {
                input
                    .spawn_empty()
                    .apply_scene(ui_shell::feathers_scalar_input())
                    .insert((control, scrubbable, AccessibleLabel(title.to_owned())));
            });
        });
}

fn material_value_scrubbable_number(
    value: &MaterialValue,
    component: u8,
) -> Option<crate::feathers::number_input::ScrubbableNumber> {
    use crate::feathers::number_input::ScrubbableNumber;

    let value_component = material_value_component(value, component)?;
    let (min, max, step) = match value {
        MaterialValue::ColorSrgb(_) => (0.0, 1.0, 0.01),
        MaterialValue::Float(_)
        | MaterialValue::Vec2(_)
        | MaterialValue::Vec3(_)
        | MaterialValue::Vec4(_) => (-f32::MAX, f32::MAX, 0.1),
        MaterialValue::Texture2D(_) | MaterialValue::Bool(_) => return None,
    };
    Some(ScrubbableNumber::new(value_component, min, max, step))
}

fn spawn_semantic_material_toggle(
    parent: &mut ChildSpawnerCommands,
    instance: MaterialId,
    parameter: MaterialParameterId,
    value: bool,
) {
    parent
        .spawn(Node {
            width: Val::Percent(100.0),
            min_height: Val::Px(27.0),
            align_items: AlignItems::Center,
            ..default()
        })
        .with_children(|row| {
            spawn_property_label(row, "Value");
            row.spawn(Node {
                flex_grow: 1.0,
                ..default()
            });
            let mut checkbox = row.spawn_empty();
            checkbox.apply_scene(ui_shell::feathers_checkbox()).insert((
                SemanticMaterialToggleControl {
                    instance,
                    parameter,
                    fallback: value,
                },
                AccessibleLabel("Material parameter value".into()),
            ));
            if value {
                checkbox.insert(Checked);
            }
        });
}

fn spawn_semantic_material_texture(
    parent: &mut ChildSpawnerCommands,
    instance: MaterialId,
    parameter: MaterialParameterId,
    value: Option<&MaterialValue>,
    session: &EditorSession,
) {
    let selected = match value {
        Some(MaterialValue::Texture2D(selected)) => Some(*selected),
        _ => None,
    };
    let current = session
        .effect
        .assets
        .iter()
        .find(|asset| Some(asset.id) == selected)
        .map_or(
            if selected.is_some() {
                "Missing texture"
            } else {
                "Drop texture from Assets"
            },
            |asset| asset.name.as_str(),
        );
    if let Some(target) =
        super::texture_drop::TextureDropTarget::parameter(session, instance, parameter)
    {
        super::texture_drop::row(parent, target, |row| {
            super::asset_picker::row(
                row,
                super::asset_drop::DropTarget::Texture(target),
                "Texture",
                current,
            );
        });
    }
}

/// The renderer's stack title — type name plus its label or repeat number (§28.5).
fn renderer_title(session: &EditorSession, renderer: &aestra_core::RendererInstance) -> String {
    let display_name = renderer_display_name(renderer);
    session.selected_layer().map_or_else(
        || display_name.to_owned(),
        |layer| aestra_compiler::renderer_instance_title(layer, renderer, display_name),
    )
}

/// The display name for a renderer, shared by the compact stack row and the inspector card.
fn renderer_display_name(renderer: &aestra_core::RendererInstance) -> &'static str {
    match renderer.properties {
        RendererProperties::Ribbon { .. } => "Ribbon Renderer",
        RendererProperties::Trail { .. } => "Trail Renderer",
        RendererProperties::Beam { .. } => "Beam Renderer",
        RendererProperties::Sprite => "Sprite Renderer",
        RendererProperties::Flipbook { .. } => "Flipbook Renderer",
        RendererProperties::Mesh { .. } => "Mesh Renderer",
        _ => "Renderer",
    }
}

/// A compact, selectable stack row for one renderer (extensible-stages M9, §28.2): its name plus the
/// shared enabled/actions controls, and a material drop target. Selecting it shows the renderer's full
/// controls in the inspector below the stack (via the global `select_properties_header` observer).
pub(super) fn spawn_renderer_stack_row(
    parent: &mut ChildSpawnerCommands,
    renderer: &aestra_core::RendererInstance,
    diagnostic_path: &str,
    session: &EditorSession,
) {
    let display_name = renderer_display_name(renderer);
    let title = renderer_title(session, renderer);
    let selected = session.selection.primary == SemanticTarget::Renderer(renderer.id);
    let base_border = if selected {
        theme::ACCENT_DIM
    } else {
        theme::BORDER
    };
    parent
        .spawn((
            super::asset_drop::RendererDropTarget {
                effect: session.effect.id,
                renderer: renderer.id,
            },
            PropertiesSemanticTarget {
                target: SemanticTarget::Renderer(renderer.id),
                base_border,
            },
            PropertiesSelectionTarget(SemanticTarget::Renderer(renderer.id)),
            StackRowSearchText::new(&title, "", &renderer.renderer_type.0),
            crate::feathers::tooltip::EditorTooltip::titled(
                display_name,
                "Controls how this emitter is drawn.",
            ),
            Node {
                width: Val::Auto,
                align_items: AlignItems::Center,
                column_gap: Val::Px(6.0),
                padding: UiRect::axes(Val::Px(8.0), Val::Px(4.0)),
                margin: UiRect::axes(Val::Px(7.0), Val::Px(1.0)),
                min_height: Val::Px(26.0),
                border: UiRect::all(Val::Px(1.0)),
                border_radius: BorderRadius::all(Val::Px(4.0)),
                ..default()
            },
            BackgroundColor(if selected {
                theme::PANEL_LIGHT
            } else if renderer.enabled {
                theme::PANEL
            } else {
                theme::PANEL_DARK
            }),
            BorderColor::all(base_border),
        ))
        .with_children(|row| {
            row.spawn((
                Text::new(title),
                bevy::feathers::theme::ThemedText,
                TextColor(if renderer.enabled {
                    theme::TEXT
                } else {
                    theme::TEXT_FAINT
                }),
                TextFont {
                    font_size: FontSize::Px(12.0),
                    ..default()
                },
                TextLayout {
                    linebreak: LineBreak::NoWrap,
                    ..default()
                },
                Pickable::IGNORE,
            ));
            row.spawn((
                Node {
                    flex_grow: 1.0,
                    ..default()
                },
                Pickable::IGNORE,
            ));
            spawn_row_diagnostics_badge(row, diagnostic_path, session);
            spawn_renderer_header_actions(row, renderer);
        });
}

/// The enabled checkbox and action menu shared by the renderer stack row and inspector card header.
fn spawn_renderer_header_actions(
    header: &mut ChildSpawnerCommands,
    renderer: &aestra_core::RendererInstance,
) {
    let mut enabled = header.spawn_empty();
    enabled.apply_scene(ui_shell::feathers_checkbox()).insert((
        RendererEnabledControl(renderer.id),
        AccessibleLabel("Enable renderer".into()),
    ));
    if renderer.enabled {
        enabled.insert(Checked);
    }
    spawn_action_menu(
        header,
        "Renderer actions",
        &[
            ComboOption {
                label: "Duplicate".into(),
                selected: false,
                action: PropertiesAction::DuplicateRenderer(renderer.id),
            },
            ComboOption {
                label: "Delete…".into(),
                selected: false,
                action: PropertiesAction::DeleteRenderer(renderer.id),
            },
        ],
    );
}

pub(super) fn spawn_renderer_card(
    parent: &mut ChildSpawnerCommands,
    renderer: &aestra_core::RendererInstance,
    diagnostic_path: &str,
    session: &EditorSession,
    catalog: &ProjectEffectCatalog,
    collapsed: bool,
    material_stack_inspector: &MaterialStackInspectorState,
    asset_server: &AssetServer,
    localizer: &Localizer,
) {
    let title = renderer_title(session, renderer);
    let base_border = if session.selection.primary == SemanticTarget::Renderer(renderer.id) {
        theme::ACCENT_DIM
    } else {
        theme::BORDER
    };
    spawn_remembered_panel_card(
        parent,
        PanelCardProps::new(&title, collapsed)
            .with_memory_key(properties_renderer_key(renderer))
            .with_help("Controls how this emitter is drawn.")
            .with_enabled(renderer.enabled)
            .with_border(base_border),
        (
            super::asset_drop::RendererDropTarget {
                effect: session.effect.id,
                renderer: renderer.id,
            },
            PropertiesSemanticTarget {
                target: SemanticTarget::Renderer(renderer.id),
                base_border,
            },
        ),
        PropertiesSelectionTarget(SemanticTarget::Renderer(renderer.id)),
        PropertiesAction::ToggleSection(PropertiesSection::Renderer(renderer.id)),
        |header| {
            let mut enabled = header.spawn_empty();
            enabled.apply_scene(ui_shell::feathers_checkbox()).insert((
                RendererEnabledControl(renderer.id),
                AccessibleLabel("Enable renderer".into()),
            ));
            if renderer.enabled {
                enabled.insert(Checked);
            }
            spawn_action_menu(
                header,
                "Renderer actions",
                &[
                    ComboOption {
                        label: "Duplicate".into(),
                        selected: false,
                        action: PropertiesAction::DuplicateRenderer(renderer.id),
                    },
                    ComboOption {
                        label: "Delete…".into(),
                        selected: false,
                        action: PropertiesAction::DeleteRenderer(renderer.id),
                    },
                ],
            );
        },
        |card| {
            if let RendererProperties::Trail {
                sampling,
                uv_mode,
                end_cap,
                ..
            } = renderer.properties
            {
                let options = [
                    aestra_core::TrailEndCap::Flat,
                    aestra_core::TrailEndCap::Rounded,
                ]
                .into_iter()
                .map(|candidate| ComboOption {
                    label: format!("{candidate:?}"),
                    selected: candidate == end_cap,
                    action: PropertiesAction::SetTrailEndCap(renderer.id, candidate),
                })
                .collect::<Vec<_>>();
                spawn_properties_combo_row(
                    card,
                    "End caps",
                    &format!("{end_cap:?}"),
                    &options,
                    None,
                );
                let options = [
                    aestra_core::TrailUvMode::Stretch,
                    aestra_core::TrailUvMode::Tile,
                ]
                .into_iter()
                .map(|candidate| ComboOption {
                    label: format!("{candidate:?}"),
                    selected: candidate == uv_mode,
                    action: PropertiesAction::SetTrailUvMode(renderer.id, candidate),
                })
                .collect::<Vec<_>>();
                spawn_properties_combo_row(
                    card,
                    "UV mode",
                    &format!("{uv_mode:?}"),
                    &options,
                    None,
                );
                if uv_mode == aestra_core::TrailUvMode::Tile {
                    spawn_renderer_scalar_control(
                        card,
                        "Tile length",
                        Some("wu"),
                        RendererNumberControl::Trail(renderer.id, TrailField::TileLength),
                        session,
                    );
                }
                let options = [
                    aestra_core::TrailSamplingMode::Time,
                    aestra_core::TrailSamplingMode::Distance,
                    aestra_core::TrailSamplingMode::Adaptive,
                ]
                .into_iter()
                .map(|candidate| ComboOption {
                    label: format!("{candidate:?}"),
                    selected: candidate == sampling,
                    action: PropertiesAction::SetTrailSampling(renderer.id, candidate),
                })
                .collect::<Vec<_>>();
                spawn_properties_combo_row(
                    card,
                    "Sampling",
                    &format!("{sampling:?}"),
                    &options,
                    None,
                );
                if sampling == aestra_core::TrailSamplingMode::Adaptive {
                    spawn_renderer_scalar_control(
                        card,
                        "Curve tolerance",
                        Some("wu"),
                        RendererNumberControl::Trail(renderer.id, TrailField::Tolerance),
                        session,
                    );
                }
                for (label, unit, field) in [
                    ("Width multiplier", None, TrailField::Width),
                    if sampling == aestra_core::TrailSamplingMode::Time {
                        ("Sample interval", Some("s"), TrailField::Interval)
                    } else if sampling == aestra_core::TrailSamplingMode::Adaptive {
                        ("Maximum spacing", Some("wu"), TrailField::Distance)
                    } else {
                        ("Sample Distance", Some("wu"), TrailField::Distance)
                    },
                    ("Trail lifetime", Some("s"), TrailField::Lifetime),
                    ("History points", None, TrailField::Points),
                    ("Maximum Trails", None, TrailField::Capacity),
                ] {
                    spawn_renderer_scalar_control(
                        card,
                        label,
                        unit,
                        RendererNumberControl::Trail(renderer.id, field),
                        session,
                    );
                }
            }
            if matches!(renderer.properties, RendererProperties::Ribbon { .. }) {
                spawn_renderer_scalar_control(
                    card,
                    "Width multiplier",
                    None,
                    RendererNumberControl::RibbonWidth(renderer.id),
                    session,
                );
                spawn_renderer_scalar_control(
                    card,
                    "Strand count",
                    None,
                    RendererNumberControl::RibbonStrands(renderer.id),
                    session,
                );
            }
            if matches!(renderer.properties, RendererProperties::Beam { .. }) {
                for (label, field) in [
                    ("properties-beam-start-x", BeamField::StartX),
                    ("properties-beam-start-y", BeamField::StartY),
                    ("properties-beam-end-x", BeamField::EndX),
                    ("properties-beam-end-y", BeamField::EndY),
                    ("properties-beam-width", BeamField::Width),
                ] {
                    spawn_renderer_scalar_control(
                        card,
                        &localizer.text(label),
                        None,
                        RendererNumberControl::Beam(renderer.id, field),
                        session,
                    );
                }
            }
            super::mesh_drop::spawn_input(card, session, renderer);
            match spawn_semantic_material_controls(
                card,
                renderer,
                session,
                catalog,
                material_stack_inspector,
                asset_server,
                localizer,
            ) {
                Ok(true) => {
                    spawn_inline_diagnostics(card, diagnostic_path, session);
                    return;
                }
                Ok(false) => {}
                Err(error) => {
                    spawn_properties_read_only_control(
                        card,
                        "Semantic material",
                        &format!("Unavailable · {error}"),
                    );
                    spawn_inline_diagnostics(card, diagnostic_path, session);
                    return;
                }
            }
            let Some(material) = session
                .effect
                .materials
                .iter()
                .find(|material| material.id == renderer.material)
            else {
                spawn_properties_read_only_control(card, "Material", "Missing");
                spawn_inline_diagnostics(card, diagnostic_path, session);
                return;
            };
            super::asset_picker::row(
                card,
                super::asset_drop::DropTarget::Material(super::asset_drop::RendererDropTarget {
                    effect: session.effect.id,
                    renderer: renderer.id,
                }),
                "Material",
                &material.name,
            );
            let blend_options = [BlendMode::Alpha, BlendMode::Additive, BlendMode::Multiply]
                .into_iter()
                .map(|blend| ComboOption {
                    label: format!("{blend:?}"),
                    selected: blend == material.blend,
                    action: PropertiesAction::SetRendererBlend(renderer.id, blend),
                })
                .collect::<Vec<_>>();
            spawn_properties_combo_row(
                card,
                "Blend",
                &format!("{:?}", material.blend),
                &blend_options,
                None,
            );
            let MaterialProperties::Sprite {
                softness, texture, ..
            } = &material.properties;
            match softness {
                MaterialInput::Constant(_) => spawn_renderer_scalar_control(
                    card,
                    "Softness",
                    None,
                    RendererNumberControl::Softness(renderer.id),
                    session,
                ),
                MaterialInput::Parameter(parameter) => spawn_properties_read_only_control(
                    card,
                    "Softness",
                    &format!("Parameter {parameter}"),
                ),
            }
            match &renderer.properties {
                RendererProperties::Sprite => {
                    let texture_name = texture
                        .and_then(|id| session.effect.assets.iter().find(|asset| asset.id == id))
                        .map_or("Procedural", |asset| asset.name.as_str());
                    let target = super::texture_drop::TextureDropTarget::sprite(
                        session,
                        renderer.id,
                        material.id,
                    );
                    super::texture_drop::row(card, target, |row| {
                        super::asset_picker::row(
                            row,
                            super::asset_drop::DropTarget::Texture(target),
                            "Texture",
                            texture_name,
                        )
                    });
                    if texture.is_some() {
                        for (label, component) in [
                            ("UV Min X", 0),
                            ("UV Min Y", 1),
                            ("UV Max X", 2),
                            ("UV Max Y", 3),
                        ] {
                            spawn_renderer_scalar_control(
                                card,
                                label,
                                None,
                                RendererNumberControl::Uv(renderer.id, component),
                                session,
                            );
                        }
                    }
                }
                RendererProperties::Flipbook {
                    flipbook,
                    time_source,
                    playback,
                    random_start,
                } => {
                    let definition = session
                        .effect
                        .flipbooks
                        .iter()
                        .find(|item| item.id == *flipbook);
                    let flipbook_options = session
                        .effect
                        .flipbooks
                        .iter()
                        .enumerate()
                        .map(|(index, candidate)| ComboOption {
                            label: candidate.name.clone(),
                            selected: candidate.id == *flipbook,
                            action: PropertiesAction::SetRendererFlipbook(renderer.id, index),
                        })
                        .collect::<Vec<_>>();
                    spawn_properties_combo_row(
                        card,
                        "Flipbook",
                        definition.map_or("Missing", |item| item.name.as_str()),
                        &flipbook_options,
                        None,
                    );
                    if let Some(definition) = definition {
                        if definition.frame_durations.is_empty() {
                            spawn_renderer_scalar_control(
                                card,
                                "Frame Rate",
                                Some("FPS"),
                                RendererNumberControl::FlipbookFrameRate(renderer.id),
                                session,
                            );
                        } else {
                            spawn_properties_read_only_control(card, "Timing", "Per frame");
                        }
                        spawn_renderer_toggle_control(
                            card,
                            "Looping",
                            definition.looping,
                            RendererToggleControl::FlipbookLooping(renderer.id),
                        );
                    }
                    let time_source_options = [
                        FlipbookTimeSource::ParticleAge,
                        FlipbookTimeSource::EffectTime,
                    ]
                    .into_iter()
                    .map(|candidate| ComboOption {
                        label: format!("{candidate:?}"),
                        selected: candidate == *time_source,
                        action: PropertiesAction::SetFlipbookTimeSource(renderer.id, candidate),
                    })
                    .collect::<Vec<_>>();
                    spawn_properties_combo_row(
                        card,
                        "Time Source",
                        &format!("{time_source:?}"),
                        &time_source_options,
                        None,
                    );
                    let playback_options = [
                        FlipbookPlaybackMode::Forward,
                        FlipbookPlaybackMode::Reverse,
                        FlipbookPlaybackMode::PingPong,
                    ]
                    .into_iter()
                    .map(|candidate| ComboOption {
                        label: format!("{candidate:?}"),
                        selected: candidate == *playback,
                        action: PropertiesAction::SetFlipbookPlayback(renderer.id, candidate),
                    })
                    .collect::<Vec<_>>();
                    spawn_properties_combo_row(
                        card,
                        "Playback",
                        &format!("{playback:?}"),
                        &playback_options,
                        None,
                    );
                    spawn_renderer_toggle_control(
                        card,
                        "Random Start",
                        *random_start,
                        RendererToggleControl::FlipbookRandomStart(renderer.id),
                    );
                }
                _ => {}
            }
            spawn_inline_diagnostics(card, diagnostic_path, session);
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renderer_action_handler_owns_renderer_creation_only() {
        let mut session = test_support::session_with_timing_slack();
        let initial = session.selected_layer().unwrap().renderers.len();
        let mut palette = ModulePaletteState {
            open: true,
            ..default()
        };
        let mut curves = CurvesState::default();
        let mut layout = WorkspaceLayout::default();

        assert!(handle_renderer_action(
            PropertiesAction::AddSpriteRenderer,
            &mut session,
            &mut palette,
            &mut curves,
            &mut layout,
        ));
        assert_eq!(
            session.selected_layer().unwrap().renderers.len(),
            initial + 1
        );
        assert!(!palette.open);
        assert!(!handle_renderer_action(
            PropertiesAction::CloseModulePalette,
            &mut session,
            &mut palette,
            &mut curves,
            &mut layout,
        ));
    }

    #[test]
    fn renderer_numeric_steps_match_authored_domains() {
        let id = RendererId::new();
        assert_eq!(
            renderer_number_step(RendererNumberControl::Softness(id)),
            0.1
        );
        assert_eq!(renderer_number_step(RendererNumberControl::Uv(id, 0)), 0.05);
        assert_eq!(
            renderer_number_step(RendererNumberControl::FlipbookFrameRate(id)),
            1.0
        );
    }

    #[test]
    fn beam_renderer_endpoint_edits_are_undoable_without_moving_playback() {
        let mut session = test_support::session_with_timing_slack();
        let before = session.effect.clone();
        session.add_beam_renderer();
        let SemanticTarget::Renderer(id) = session.selection.primary else {
            panic!("the added beam should be selected: {}", session.status);
        };
        let control = RendererNumberControl::Beam(id, BeamField::EndY);
        session.seek_time(0.5);
        assert_eq!(renderer_number_input_value(&session, control), Some(0.0));
        let command = renderer_numeric_scrub_command(&session, control, 18.25).unwrap();
        assert!(session.execute("Moved beam endpoint", command, false));
        assert_eq!(renderer_number_input_value(&session, control), Some(18.25));
        assert_eq!(session.preview().unwrap().time(), 0.5);
        assert_eq!(session.time(), 0.5);
        session.undo();
        assert_eq!(renderer_number_input_value(&session, control), Some(0.0));
        session.undo();
        assert_eq!(session.effect, before);
    }

    #[test]
    fn ribbon_width_uses_feather_scrubbing_and_transactional_properties() {
        let mut session = test_support::session_with_timing_slack();
        let emitter = session.selected_layer().unwrap().id;
        let renderer = session.selected_layer().unwrap().renderers[0].id;
        session
            .effect
            .emitters
            .iter_mut()
            .find(|e| e.id == emitter)
            .unwrap()
            .renderers[0]
            .properties = RendererProperties::Ribbon {
            width: 2.0,
            strand_count: 3,
        };
        let control = RendererNumberControl::RibbonWidth(renderer);
        assert_eq!(renderer_number_input_value(&session, control), Some(2.0));
        let _input = renderer_scrubbable_number(&session, control);
        assert_eq!(renderer_number_step(control), 0.1);
        let command = renderer_numeric_scrub_command(&session, control, -2.0).unwrap();
        assert!(
            matches!(command, EffectCommand::SetRendererProperties { properties: RendererProperties::Ribbon { width, strand_count: 3 }, .. } if width == 0.001)
        );
        assert!(renderer_numeric_scrub_command(&session, control, f32::NAN).is_none());
    }

    #[test]
    fn ribbon_strands_use_integer_feather_scrubbing_and_undo_redo() {
        let mut session = test_support::session_with_timing_slack();
        let lab = EffectAsset::from_ron(include_str!(
            "../../../../assets/test/effects/ribbon_lab.aestra.ron"
        ))
        .unwrap();
        session.effect.material_instances = lab.material_instances;
        let target = &mut session.effect.emitters[0].renderers[0];
        target.material = session.effect.material_instances[0].id;
        let renderer = target.id;
        target.renderer_type = aestra_core::RendererTypeId(aestra_core::RENDERER_RIBBON.into());
        target.properties = RendererProperties::Ribbon {
            width: 2.0,
            strand_count: 3,
        };
        let control = RendererNumberControl::RibbonStrands(renderer);
        let widget = renderer_scrubbable_number(&session, control);
        assert_eq!(
            (widget.value, widget.min, widget.max, widget.step),
            (3.0, 1.0, 256.0, 1.0)
        );
        assert!(renderer_numeric_scrub_command(&session, control, f32::INFINITY).is_none());
        for (value, expected) in [(-2.0, 1), (3.6, 4), (500.0, 256)] {
            let command = renderer_numeric_scrub_command(&session, control, value).unwrap();
            assert!(matches!(&command, EffectCommand::SetRendererProperties {
                properties: RendererProperties::Ribbon { width: 2.0, strand_count }, ..
            } if *strand_count == expected));
        }
        let command = renderer_numeric_scrub_command(&session, control, 5.0).unwrap();
        assert!(session.execute("Change strand count", command, true));
        assert_eq!(renderer_number_input_value(&session, control), Some(5.0));
        session.undo();
        assert_eq!(renderer_number_input_value(&session, control), Some(3.0));
        session.redo();
        assert_eq!(renderer_number_input_value(&session, control), Some(5.0));
    }

    #[test]
    fn trail_controls_preserve_sibling_values_and_clamp_history_budget() {
        let mut session = test_support::session_with_timing_slack();
        let emitter = session.selected_layer().unwrap().id;
        let renderer = session.selected_layer().unwrap().renderers[0].id;
        session
            .effect
            .emitters
            .iter_mut()
            .find(|e| e.id == emitter)
            .unwrap()
            .renderers[0]
            .properties = RendererProperties::Trail {
            width: 2.0,
            sample_interval: 0.025,
            lifetime: 0.5,
            max_points: 32,
            max_trails: 0,
            sampling: aestra_core::TrailSamplingMode::Time,
            sample_distance: 0.1,
            curve_tolerance: 0.01,
            uv_mode: aestra_core::TrailUvMode::Stretch,
            tile_length: 1.0,
            end_cap: aestra_core::TrailEndCap::Flat,
        };
        let control = RendererNumberControl::Trail(renderer, TrailField::Points);
        let widget = renderer_scrubbable_number(&session, control);
        assert_eq!((widget.min, widget.max, widget.step), (2.0, 64.0, 1.0));
        let command = renderer_numeric_scrub_command(&session, control, 500.0).unwrap();
        assert!(matches!(
            command,
            EffectCommand::SetRendererProperties {
                properties: RendererProperties::Trail {
                    width: 2.0,
                    sample_interval: 0.025,
                    lifetime: 0.5,
                    max_points: 64,
                    max_trails: 0,
                    sampling: aestra_core::TrailSamplingMode::Time,
                    sample_distance: 0.1,
                    curve_tolerance: 0.01,
                    uv_mode: aestra_core::TrailUvMode::Stretch,
                    tile_length: 1.0,
                    end_cap: aestra_core::TrailEndCap::Flat,
                },
                ..
            }
        ));
        assert!(renderer_numeric_scrub_command(&session, control, f32::NAN).is_none());
    }

    #[test]
    fn trail_capacity_uses_parent_minimum_and_rounds_without_changing_other_properties() {
        let mut session = test_support::session_with_timing_slack();
        let emitter = session.selected_layer().unwrap().id;
        let renderer = session.selected_layer().unwrap().renderers[0].id;
        session
            .effect
            .emitters
            .iter_mut()
            .find(|e| e.id == emitter)
            .unwrap()
            .renderers[0]
            .properties = RendererProperties::Trail {
            width: 2.0,
            sample_interval: 0.025,
            lifetime: 0.5,
            max_points: 32,
            max_trails: 0,
            sampling: aestra_core::TrailSamplingMode::Time,
            sample_distance: 0.1,
            curve_tolerance: 0.01,
            uv_mode: aestra_core::TrailUvMode::Stretch,
            tile_length: 1.0,
            end_cap: aestra_core::TrailEndCap::Flat,
        };
        let control = RendererNumberControl::Trail(renderer, TrailField::Capacity);
        let widget = renderer_scrubbable_number(&session, control);
        let parents = session.selected_layer().unwrap().max_particles;
        assert_eq!(
            (widget.value, widget.min, widget.max, widget.step),
            (parents as f32, parents as f32, u32::MAX as f32, 1.0)
        );
        for (input, expected) in [(0.0, parents), (5000.0, 5000), (511.6, 512)] {
            let command = renderer_numeric_scrub_command(&session, control, input).unwrap();
            assert!(
                matches!(command, EffectCommand::SetRendererProperties { properties: RendererProperties::Trail { max_trails, max_points: 32, width: 2.0, .. }, .. } if max_trails == expected)
            );
        }
    }

    #[test]
    fn trail_sampling_mode_and_distance_are_transactional_and_preserve_time_settings() {
        let mut session = test_support::session_with_timing_slack();
        let emitter = session.selected_layer().unwrap().id;
        let renderer = session.selected_layer().unwrap().renderers[0].id;
        let target = &mut session
            .effect
            .emitters
            .iter_mut()
            .find(|e| e.id == emitter)
            .unwrap()
            .renderers[0];
        target.renderer_type = aestra_core::RendererTypeId(aestra_core::RENDERER_TRAIL.into());
        target.properties = RendererProperties::Trail {
            width: 2.0,
            sample_interval: 0.025,
            lifetime: 0.5,
            max_points: 32,
            max_trails: 0,
            sampling: aestra_core::TrailSamplingMode::Time,
            sample_distance: 0.3,
            curve_tolerance: 0.01,
            uv_mode: aestra_core::TrailUvMode::Stretch,
            tile_length: 1.0,
            end_cap: aestra_core::TrailEndCap::Flat,
        };
        let command =
            trail_sampling_command(&session, renderer, aestra_core::TrailSamplingMode::Distance)
                .unwrap();
        assert!(matches!(
            command,
            EffectCommand::SetRendererProperties {
                properties: RendererProperties::Trail {
                    sampling: aestra_core::TrailSamplingMode::Distance,
                    sample_distance: 0.3,
                    curve_tolerance: 0.01,
                    sample_interval: 0.025,
                    ..
                },
                ..
            }
        ));
        let control = RendererNumberControl::Trail(renderer, TrailField::Distance);
        let widget = renderer_scrubbable_number(&session, control);
        assert_eq!((widget.value, widget.min), (0.3, 0.001));
        assert!(matches!(
            renderer_numeric_scrub_command(&session, control, -1.0).unwrap(),
            EffectCommand::SetRendererProperties {
                properties: RendererProperties::Trail {
                    sample_distance: 0.001,
                    curve_tolerance: 0.01,
                    sample_interval: 0.025,
                    ..
                },
                ..
            }
        ));
        assert!(renderer_numeric_scrub_command(&session, control, f32::NAN).is_none());
        assert!(session.execute("Change sampling", command, true));
        let command =
            trail_sampling_command(&session, renderer, aestra_core::TrailSamplingMode::Time)
                .unwrap();
        assert!(matches!(
            command,
            EffectCommand::SetRendererProperties {
                properties: RendererProperties::Trail {
                    sample_distance: 0.3,
                    curve_tolerance: 0.01,
                    sample_interval: 0.025,
                    ..
                },
                ..
            }
        ));
    }

    #[test]
    fn adaptive_trail_controls_are_scrubbable_undoable_and_preserve_other_modes() {
        let mut session = test_support::session_with_timing_slack();
        let target = &mut session.effect.emitters[0].renderers[0];
        let renderer = target.id;
        target.renderer_type = aestra_core::RendererTypeId(aestra_core::RENDERER_TRAIL.into());
        target.properties = RendererProperties::Trail {
            width: 1.0,
            sample_interval: 0.025,
            lifetime: 1.0,
            max_points: 32,
            max_trails: 0,
            sampling: aestra_core::TrailSamplingMode::Time,
            sample_distance: 2.0,
            curve_tolerance: 0.01,
            uv_mode: aestra_core::TrailUvMode::Tile,
            tile_length: 2.0,
            end_cap: aestra_core::TrailEndCap::Rounded,
        };
        let command =
            trail_sampling_command(&session, renderer, aestra_core::TrailSamplingMode::Adaptive)
                .unwrap();
        assert!(session.execute("Adaptive sampling", command, true));
        let control = RendererNumberControl::Trail(renderer, TrailField::Tolerance);
        let widget = renderer_scrubbable_number(&session, control);
        assert_eq!(
            (widget.value, widget.min, widget.step),
            (0.01, 0.001, 0.005)
        );
        assert!(renderer_numeric_scrub_command(&session, control, f32::INFINITY).is_none());
        let command = renderer_numeric_scrub_command(&session, control, 0.05).unwrap();
        assert!(session.execute("Curve tolerance", command, true));
        session.undo();
        assert_eq!(renderer_number_input_value(&session, control), Some(0.01));
        session.redo();
        assert_eq!(renderer_number_input_value(&session, control), Some(0.05));
        assert!(matches!(
            session.selected_layer().unwrap().renderers[0].properties,
            RendererProperties::Trail {
                sampling: aestra_core::TrailSamplingMode::Adaptive,
                sample_interval: 0.025,
                sample_distance: 2.0,
                tile_length: 2.0,
                end_cap: aestra_core::TrailEndCap::Rounded,
                ..
            }
        ));
    }

    #[test]
    fn sprite_renderer_softness_uses_the_shared_scrubbable_number_contract() {
        let session = test_support::session_with_timing_slack();
        let renderer = session.selected_layer().unwrap().renderers[0].id;

        let input = renderer_scrubbable_number(&session, RendererNumberControl::Softness(renderer));

        assert_eq!(input.min, 0.0);
        assert_eq!(input.max, f32::MAX);
        assert_eq!(input.step, 0.1);
        assert_eq!(
            input.value,
            renderer_number_input_value(&session, RendererNumberControl::Softness(renderer))
                .unwrap()
        );
    }

    #[test]
    fn trail_uv_mode_and_tile_length_use_undoable_shared_controls() {
        let mut session = test_support::session_with_timing_slack();
        let emitter = session.selected_layer().unwrap().id;
        let renderer = session.selected_layer().unwrap().renderers[0].id;
        let target = &mut session
            .effect
            .emitters
            .iter_mut()
            .find(|e| e.id == emitter)
            .unwrap()
            .renderers[0];
        target.renderer_type = aestra_core::RendererTypeId(aestra_core::RENDERER_TRAIL.into());
        target.properties = RendererProperties::Trail {
            width: 1.0,
            sample_interval: 0.025,
            lifetime: 0.5,
            max_points: 32,
            max_trails: 0,
            sampling: aestra_core::TrailSamplingMode::Distance,
            sample_distance: 0.3,
            curve_tolerance: 0.01,
            uv_mode: aestra_core::TrailUvMode::Stretch,
            tile_length: 8.0,
            end_cap: aestra_core::TrailEndCap::Flat,
        };
        let before = target.properties.clone();
        let command = trail_uv_command(&session, renderer, aestra_core::TrailUvMode::Tile).unwrap();
        assert!(session.execute("Tile UVs", command, true));
        let control = RendererNumberControl::Trail(renderer, TrailField::TileLength);
        let widget = renderer_scrubbable_number(&session, control);
        assert_eq!((widget.value, widget.min, widget.step), (8.0, 0.001, 0.1));
        assert!(renderer_numeric_scrub_command(&session, control, f32::NAN).is_none());
        let command = renderer_numeric_scrub_command(&session, control, -1.0).unwrap();
        assert!(session.execute("Tile length", command, true));
        assert!(matches!(
            session.selected_layer().unwrap().renderers[0].properties,
            RendererProperties::Trail {
                uv_mode: aestra_core::TrailUvMode::Tile,
                tile_length: 0.001,
                end_cap: aestra_core::TrailEndCap::Flat,
                sample_distance: 0.3,
                curve_tolerance: 0.01,
                ..
            }
        ));
        session.undo();
        session.undo();
        assert_eq!(
            session.selected_layer().unwrap().renderers[0].properties,
            before
        );
        let command =
            trail_end_cap_command(&session, renderer, aestra_core::TrailEndCap::Rounded).unwrap();
        assert!(session.execute("Rounded caps", command, true));
        assert!(matches!(
            session.selected_layer().unwrap().renderers[0].properties,
            RendererProperties::Trail {
                end_cap: aestra_core::TrailEndCap::Rounded,
                tile_length: 8.0,
                sample_distance: 0.3,
                curve_tolerance: 0.01,
                ..
            }
        ));
        session.undo();
        assert_eq!(
            session.selected_layer().unwrap().renderers[0].properties,
            before
        );
    }

    #[test]
    fn semantic_color_and_stack_numbers_use_the_shared_scrubbable_contract() {
        let color = MaterialValue::ColorSrgb([0.2, 0.4, 0.6, 0.8]);
        let blue = material_value_scrubbable_number(&color, 2).unwrap();
        assert_eq!(blue.value, 0.6);
        assert_eq!((blue.min, blue.max, blue.step), (0.0, 1.0, 0.01));

        let power = material_value_scrubbable_number(&MaterialValue::Float(3.5), 0).unwrap();
        assert_eq!(power.value, 3.5);
        assert_eq!(power.step, 0.1);
        assert_eq!((power.min, power.max), (-f32::MAX, f32::MAX));

        assert!(material_value_scrubbable_number(&MaterialValue::Bool(true), 0).is_none());
    }

    #[test]
    fn material_stack_move_options_describe_final_relative_positions() {
        let entries = [
            MaterialStackEntry {
                expression: aestra_core::MaterialExpressionId::from_u128(0x7100),
                kind: aestra_compiler::MaterialStackModifierKind::PanUv,
                enabled: true,
            },
            MaterialStackEntry {
                expression: aestra_core::MaterialExpressionId::from_u128(0x7101),
                kind: aestra_compiler::MaterialStackModifierKind::RotateUv,
                enabled: true,
            },
            MaterialStackEntry {
                expression: aestra_core::MaterialExpressionId::from_u128(0x7102),
                kind: aestra_compiler::MaterialStackModifierKind::ScaleUv,
                enabled: true,
            },
        ];
        let mut program = aestra_core::material::MaterialProgram::additive_sprite("Options");
        program.id = MaterialProgramId::from_u128(0x70ff);

        assert_eq!(
            material_stack_modifier_options(
                &program,
                &entries,
                1,
                &[
                    MaterialStackMoveTarget { index: 0 },
                    MaterialStackMoveTarget { index: 2 },
                ],
            )
            .into_iter()
            .map(|option| option.label)
            .collect::<Vec<_>>(),
            vec!["Edit settings", "Before UV Pan", "After UV Scale"]
        );
    }

    #[test]
    fn material_stack_insert_options_name_the_modifier_and_edge() {
        let pan = aestra_core::MaterialExpressionId::from_u128(0x7110);
        let entries = [MaterialStackEntry {
            expression: pan,
            kind: aestra_compiler::MaterialStackModifierKind::PanUv,
            enabled: true,
        }];
        let options = material_stack_insert_options(
            MaterialProgramId::from_u128(0x7111),
            &entries,
            &[
                MaterialStackInsertTarget {
                    index: 0,
                    kind: aestra_compiler::MaterialStackModifierKind::RotateUv,
                },
                MaterialStackInsertTarget {
                    index: 1,
                    kind: aestra_compiler::MaterialStackModifierKind::ScaleUv,
                },
            ],
        );
        assert_eq!(
            options
                .iter()
                .map(|option| option.label.as_str())
                .collect::<Vec<_>>(),
            vec!["UV Rotate · First", "UV Scale · After UV Pan"]
        );
        assert!(matches!(
            options[0].action,
            PropertiesAction::InsertSemanticMaterialModifier {
                placement: MaterialInsertionPoint::Start,
                ..
            }
        ));
        assert!(matches!(
            options[1].action,
            PropertiesAction::InsertSemanticMaterialModifier {
                placement: MaterialInsertionPoint::After(anchor),
                ..
            } if anchor == pan
        ));
    }

    #[test]
    fn material_stack_preset_options_name_the_chain_and_edge() {
        let base = aestra_core::MaterialExpressionId::from_u128(0x7120);
        let entries = [MaterialStackEntry {
            expression: base,
            kind: aestra_compiler::MaterialStackModifierKind::BaseTexture,
            enabled: true,
        }];
        let catalog = MaterialCompiler.material_preset_catalog();
        let options = material_stack_preset_options(
            MaterialProgramId::from_u128(0x7121),
            &entries,
            &[
                MaterialStackPresetTarget {
                    index: 0,
                    preset: aestra_compiler::MATERIAL_PRESET_UV_DRIFT,
                },
                MaterialStackPresetTarget {
                    index: 1,
                    preset: aestra_compiler::MATERIAL_PRESET_SOFT_DISSOLVE,
                },
            ],
            &catalog,
        );
        assert_eq!(
            options
                .iter()
                .map(|option| option.label.as_str())
                .collect::<Vec<_>>(),
            vec![
                "Motion · UV Drift · First",
                "Masking · Soft Dissolve · After Base Texture"
            ]
        );
        assert!(matches!(
            options[0].action,
            PropertiesAction::InsertSemanticMaterialPreset {
                placement: MaterialInsertionPoint::Start,
                ..
            }
        ));
        assert!(matches!(
            options[1].action,
            PropertiesAction::InsertSemanticMaterialPreset {
                placement: MaterialInsertionPoint::After(anchor),
                ..
            } if anchor == base
        ));
    }

    #[test]
    fn semantic_material_numeric_edits_preserve_vector_and_random_components() {
        let mut session = test_support::session_with_timing_slack();
        let instance = MaterialId::from_u128(0x7200);
        let parameter = MaterialParameterId::from_u128(0x7201);
        session
            .effect
            .material_instances
            .push(aestra_core::material::MaterialInstance {
                id: instance,
                program: aestra_core::material::MaterialProgramRef::BuiltIn(
                    aestra_core::MaterialProgramId::from_u128(0x7202),
                ),
                values: std::collections::BTreeMap::new(),
                render_state: aestra_core::material::MaterialRenderState::additive_sprite(),
            });
        let constant = SemanticMaterialNumberControl {
            instance,
            parameter,
            slot: SemanticMaterialValueSlot::Constant,
            component: 1,
            fallback: MaterialValue::Vec3([1.0, 2.0, 3.0]),
        };
        assert_eq!(
            updated_semantic_material_value(&session, &constant, 8.0),
            Some(MaterialParameterValue::Constant(MaterialValue::Vec3([
                1.0, 8.0, 3.0
            ])))
        );

        session.effect.material_instances[0].values.insert(
            parameter,
            MaterialParameterValue::RandomRange {
                min: MaterialValue::Vec2([1.0, 2.0]),
                max: MaterialValue::Vec2([3.0, 4.0]),
                domain: aestra_core::material::MaterialEvaluationDomain::Emitter,
            },
        );
        let random_maximum = SemanticMaterialNumberControl {
            instance,
            parameter,
            slot: SemanticMaterialValueSlot::RandomMaximum,
            component: 0,
            fallback: MaterialValue::Vec2([3.0, 4.0]),
        };
        assert_eq!(
            updated_semantic_material_value(&session, &random_maximum, 9.0),
            Some(MaterialParameterValue::RandomRange {
                min: MaterialValue::Vec2([1.0, 2.0]),
                max: MaterialValue::Vec2([9.0, 4.0]),
                domain: aestra_core::material::MaterialEvaluationDomain::Emitter,
            })
        );
    }

    #[test]
    fn semantic_material_sources_filter_bindings_by_scope_exposure_and_type() {
        let mut session = test_support::session_with_timing_slack();
        let exposed_scalar = ParameterId::from_u128(0x7300);
        let hidden_scalar = ParameterId::from_u128(0x7301);
        let exposed_vector = ParameterId::from_u128(0x7302);
        session.effect.parameters.extend([
            EffectParameter {
                id: exposed_scalar,
                name: "Intensity".into(),
                default: Value::Scalar(1.0),
                exposed: true,
            },
            EffectParameter {
                id: hidden_scalar,
                name: "Internal intensity".into(),
                default: Value::Scalar(2.0),
                exposed: false,
            },
            EffectParameter {
                id: exposed_vector,
                name: "Direction".into(),
                default: Value::Vec3([0.0, 1.0, 0.0]),
                exposed: true,
            },
        ]);
        let descriptor = MaterialControlDescriptor {
            id: MaterialParameterId::from_u128(0x7303),
            name: "Intensity".into(),
            value_type: MaterialValueType::Float,
            evaluation_domain: aestra_core::material::MaterialEvaluationDomain::Effect,
            control: MaterialControlKind::Number,
            default_value: Some(MaterialValue::Float(1.0)),
            current_value: Some(MaterialParameterValue::Constant(MaterialValue::Float(1.0))),
            value_origin: aestra_compiler::MaterialControlValueOrigin::ProgramDefault,
            supported_sources: vec![
                MaterialControlSource::Constant,
                MaterialControlSource::EffectParameter,
                MaterialControlSource::RandomRange,
            ],
            resource_constraint: None,
        };

        assert!(semantic_material_source_is_supported(
            &descriptor,
            SemanticMaterialSourceChoice::Constant,
            &session,
        ));
        assert!(semantic_material_source_is_supported(
            &descriptor,
            SemanticMaterialSourceChoice::RandomRange,
            &session,
        ));
        assert!(semantic_material_source_is_supported(
            &descriptor,
            SemanticMaterialSourceChoice::EffectParameter(exposed_scalar),
            &session,
        ));
        assert!(!semantic_material_source_is_supported(
            &descriptor,
            SemanticMaterialSourceChoice::EffectParameter(hidden_scalar),
            &session,
        ));
        assert!(!semantic_material_source_is_supported(
            &descriptor,
            SemanticMaterialSourceChoice::EffectParameter(exposed_vector),
            &session,
        ));
        assert!(!semantic_material_source_is_supported(
            &descriptor,
            SemanticMaterialSourceChoice::EmitterParameter(exposed_scalar),
            &session,
        ));
    }

    #[test]
    fn switching_a_random_material_source_to_constant_uses_its_midpoint() {
        let session = test_support::session_with_timing_slack();
        let descriptor = MaterialControlDescriptor {
            id: MaterialParameterId::from_u128(0x7400),
            name: "Tint".into(),
            value_type: MaterialValueType::Color,
            evaluation_domain: aestra_core::material::MaterialEvaluationDomain::Instance,
            control: MaterialControlKind::Color,
            default_value: Some(MaterialValue::ColorSrgb([1.0; 4])),
            current_value: Some(MaterialParameterValue::RandomRange {
                min: MaterialValue::ColorSrgb([0.0, 0.2, 0.4, 0.6]),
                max: MaterialValue::ColorSrgb([1.0, 0.8, 0.6, 1.0]),
                domain: aestra_core::material::MaterialEvaluationDomain::Instance,
            }),
            value_origin: aestra_compiler::MaterialControlValueOrigin::InstanceOverride,
            supported_sources: vec![
                MaterialControlSource::Constant,
                MaterialControlSource::RandomRange,
            ],
            resource_constraint: None,
        };

        assert_eq!(
            semantic_material_constant_value(&descriptor, &session),
            Some(MaterialValue::ColorSrgb([0.5, 0.5, 0.5, 0.8]))
        );
    }

    #[test]
    fn reflected_render_state_options_never_create_an_invalid_intermediate_state() {
        let current = MaterialRenderState::additive_sprite();
        let alpha = MaterialRenderState {
            blend: BlendMode::Alpha,
            ..current
        };
        let depth_disabled = MaterialRenderState {
            depth_test: MaterialDepthTest::Disabled,
            ..current
        };
        let multi_field_variant = MaterialRenderState {
            blend: BlendMode::Alpha,
            cull_mode: MaterialCullMode::Back,
            ..current
        };
        let policy = MaterialRenderStatePolicy {
            default: current,
            allowed: vec![current, alpha, depth_disabled, multi_field_variant],
        };

        assert_eq!(
            semantic_render_state_candidates(&policy, current, SemanticRenderStateField::Blend),
            vec![current, alpha]
        );
        assert_eq!(
            semantic_render_state_candidates(&policy, current, SemanticRenderStateField::DepthTest,),
            vec![current, depth_disabled]
        );
        assert_eq!(
            semantic_render_state_candidates(&policy, current, SemanticRenderStateField::CullMode),
            vec![current]
        );
    }

    #[test]
    fn semantic_render_state_edits_join_shared_effect_history() {
        let mut session = test_support::session_with_timing_slack();
        let instance_id = MaterialId::from_u128(0x7500);
        let program_id = aestra_core::MaterialProgramId::from_u128(0x7501);
        let current = MaterialRenderState::additive_sprite();
        let alpha = MaterialRenderState {
            blend: BlendMode::Alpha,
            ..current
        };
        let mut program = aestra_core::material::MaterialProgram::additive_sprite("Flexible");
        program.id = program_id;
        program.render_state_policy.allowed.push(alpha);
        session
            .effect
            .material_instances
            .push(aestra_core::material::MaterialInstance {
                id: instance_id,
                program: aestra_core::material::MaterialProgramRef::Project(program_id),
                values: std::collections::BTreeMap::new(),
                render_state: current,
            });

        assert!(session.set_material_instance_render_state(&[program], instance_id, alpha));
        assert_eq!(session.effect.material_instances[0].render_state, alpha);
        assert!(session.can_undo());

        session.undo();
        assert_eq!(session.effect.material_instances[0].render_state, current);
    }
}
