//! Versioned, engine-neutral persistence for compiled Aestra effects.
//!
//! The artifact schema deliberately mirrors semantic runtime data through explicit DTOs instead
//! of serializing [`aestra_runtime::CompiledEffect`] directly. This keeps the persisted contract
//! independent from Rust's in-memory representation and makes version changes reviewable.

use aestra_core::{
    AssetId, AssetKind, BlendMode, ChoreographyEventId, ChoreographyEventPayload, Collider,
    ColorKey, Curve, CurveKey, EffectAssetRef, EffectClipId, EffectClipSeed, EffectId,
    EffectPlaybackMode, EmitterId, EmitterRegionId, EmitterShape, EmitterTransform,
    FlipbookPlaybackMode, FlipbookTimeSource, Gradient, MaterialId, ModuleId, ParameterId,
    PropertyBag, PropertyEvaluationDomain, RendererId, RendererTypeId, ScalarRange, UvRect,
    ValueType, Vec3Range,
    material::{MaterialInstance, MaterialProgram},
};
use aestra_runtime::{
    CompiledAsset, CompiledChoreographyEvent, CompiledCurve, CompiledEffect, CompiledEffectClip,
    CompiledEmitter, CompiledFlipbook, CompiledGradient, CompiledMaterial, CompiledParameter,
    CompiledParameterOverride, CompiledVec3Curve, EffectRequirements, ExecutionPlan, Expression,
    Instruction, IrLocation, MaterialColorPlan, OptimizationStats, ParameterSlot,
    ParticleAttribute, ParticleLayout, RendererCapability, RendererPlan, RendererPlanKind,
    RuntimeStage, RuntimeValue, ScalarSource, SimulationClass, SimulationSeekMode, VectorSource,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use thiserror::Error;

mod particle_lights;
mod v4;
use particle_lights::SceneOutputV7;
use v4::{BindingForwardV4, BindingV4, ExtensionStageV4, HostFieldV4};

pub const ARTIFACT_MAGIC: &str = "AESTRA-COMPILED";
/// v3 added the per-emitter simulation class (hybrid roadmap M2/M3, unified U3). v4 adds compiled
/// host bindings and clip binding forwards (host bindings HB2) together with plugin extension stages
/// and their Execution IR (extensible-stages M10), as one coordinated bump. Artifacts are compiled
/// output: older versions are recompiled from source, never migrated. v5 adds
/// explicit velocity distributions; older readers must not silently ignore
/// the new mode and run a legacy cone instead.
/// v6 adds representative authored scene-light bindings; old readers must not
/// silently ignore lighting behavior. Recompile v5 artifacts from source.
/// v7 persists material-free particle scene-output plans and their quality limits.
/// Recompile v6 artifacts rather than silently dropping particle lighting.
/// v8 persists per-frame flipbook holds.
pub const CURRENT_ARTIFACT_VERSION: u32 = 8;

#[derive(Debug, Error)]
pub enum ArtifactError {
    #[error("could not serialize the compiled artifact: {0}")]
    Serialize(#[from] ron::Error),
    #[error("compiled artifact is not valid UTF-8: {0}")]
    Utf8(#[from] std::str::Utf8Error),
    #[error("could not parse the compiled artifact: {0}")]
    Parse(#[from] ron::error::SpannedError),
    #[error("compiled artifact magic '{found}' is invalid; expected '{ARTIFACT_MAGIC}'")]
    InvalidMagic { found: String },
    #[error(
        "compiled artifact format version {found} is unsupported; expected \
         {CURRENT_ARTIFACT_VERSION}"
    )]
    UnsupportedVersion { found: u32 },
    #[error("compiled artifact field '{path}' is invalid: {message}")]
    InvalidData { path: String, message: String },
}

/// Encodes one immutable compiled effect into the versioned prototype artifact format.
pub fn encode_effect(effect: &CompiledEffect) -> Result<Vec<u8>, ArtifactError> {
    let envelope = ArtifactEnvelopeV1 {
        magic: ARTIFACT_MAGIC.to_owned(),
        format_version: CURRENT_ARTIFACT_VERSION,
        effect: EffectV1::try_from(effect)?,
    };
    Ok(ron::ser::to_string(&envelope)?.into_bytes())
}

/// Decodes one versioned prototype artifact into a runtime-ready compiled effect.
pub fn decode_effect(bytes: &[u8]) -> Result<CompiledEffect, ArtifactError> {
    let text = std::str::from_utf8(bytes)?;
    let envelope: ArtifactEnvelopeV1 = ron::de::from_str(text)?;
    if envelope.magic != ARTIFACT_MAGIC {
        return Err(ArtifactError::InvalidMagic {
            found: envelope.magic,
        });
    }
    if envelope.format_version != CURRENT_ARTIFACT_VERSION {
        return Err(ArtifactError::UnsupportedVersion {
            found: envelope.format_version,
        });
    }
    envelope.effect.try_into()
}

#[derive(Debug, Serialize, Deserialize)]
struct ArtifactEnvelopeV1 {
    magic: String,
    format_version: u32,
    effect: EffectV1,
}

#[derive(Debug, Serialize, Deserialize)]
struct EffectV1 {
    source: EffectId,
    name: String,
    duration: f32,
    playback_mode: EffectPlaybackMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host_transform_track: Option<aestra_core::HostTransformTrack>,
    seek_mode: SeekModeV1,
    assets: Vec<AssetV1>,
    flipbooks: Vec<FlipbookV1>,
    materials: Vec<MaterialV1>,
    material_programs: Vec<SemanticMaterialProgramV2>,
    material_instances: Vec<SemanticMaterialInstanceV2>,
    parameters: Vec<ParameterV1>,
    /// Host binding slots, in slot order (v4).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    bindings: Vec<BindingV4>,
    /// Module inputs read from host binding fields, after the parameters in input order (v4).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    host_fields: Vec<HostFieldV4>,
    /// The effect's own simulation stages (fluid F2, v4 additive).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    extension_stages: Vec<ExtensionStageV4>,
    particle_layout: ParticleLayoutV1,
    emitters: Vec<EmitterV1>,
    effect_clips: Vec<EffectClipV1>,
    choreography_events: Vec<ChoreographyEventV1>,
    /// Particle event links (host bindings HB9b, v4 additive).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    event_links: Vec<EventLinkV4>,
    /// Effect-scale event routes (event system E3, v4 additive).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    event_routes: Vec<EventRouteV4>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    point_lights: Vec<PointLightV6>,
    /// Declared event inputs and outputs (event system E1, v4 additive).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    event_inputs: Vec<aestra_core::EventDefinition>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    event_outputs: Vec<aestra_core::EventDefinition>,
    requirements: RequirementsV1,
    max_particles: u64,
    source_map: Vec<SourceMapEntryV1>,
    optimizations: OptimizationStatsV1,
    /// The quality tier compiled for (fluid F12, additive): absent for `high`, the authored effect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tier: Option<TierV4>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PointLightV6 {
    source: aestra_core::EventRouteId,
    route: u32,
    pulse: aestra_core::PointLightPulse,
    color_parameter: Option<(u32, f32)>,
}

impl PointLightV6 {
    fn encode(
        light: &aestra_runtime::CompiledPointLightBinding,
        index: usize,
    ) -> Result<Self, ArtifactError> {
        let path = format!("effect.point_lights[{index}]");
        Ok(Self {
            source: light.source,
            route: encode_u32(light.route, format!("{path}.route"))?,
            pulse: light.pulse.clone(),
            color_parameter: light
                .color_parameter
                .map(|(slot, age)| {
                    Ok::<_, ArtifactError>((
                        encode_u32(slot.0, format!("{path}.color_parameter"))?,
                        age,
                    ))
                })
                .transpose()?,
        })
    }
    fn decode(
        self,
        index: usize,
        routes: &[aestra_runtime::CompiledEventRoute],
        parameters: &[CompiledParameter],
    ) -> Result<aestra_runtime::CompiledPointLightBinding, ArtifactError> {
        let path = format!("effect.point_lights[{index}]");
        if self.source.is_nil() {
            return invalid(
                format!("{path}.source"),
                "light binding identity cannot be nil",
            );
        }
        let route = decode_usize(self.route.into(), format!("{path}.route"))?;
        let Some(aestra_runtime::CompiledEventRoute::ParticleOutput(output)) = routes.get(route)
        else {
            return invalid(format!("{path}.route"), "missing particle output route");
        };
        if output.aggregation != aestra_core::EventAggregation::FirstPerTick
            || routes
                .iter()
                .filter(|r| {
                    matches!(r, aestra_runtime::CompiledEventRoute::ParticleOutput(r)
                if r.source == output.source && r.output == output.output)
                })
                .count()
                != 1
        {
            return invalid(
                format!("{path}.route"),
                "light route must be unambiguous and FirstPerTick",
            );
        }
        if !self.pulse.is_valid() {
            return invalid(format!("{path}.pulse"), "invalid point-light pulse");
        }
        let color_parameter = if let Some((slot, age)) = self.color_parameter {
            let slot = decode_usize(slot.into(), format!("{path}.color_parameter"))?;
            if !age.is_finite()
                || !(0.0..=1.0).contains(&age)
                || !parameters
                    .get(slot)
                    .is_some_and(|p| p.value_type == ValueType::Gradient)
            {
                return invalid(
                    format!("{path}.color_parameter"),
                    "requires a gradient slot and sample age in 0..1",
                );
            }
            Some((ParameterSlot(slot), age))
        } else {
            None
        };
        let binding = aestra_runtime::CompiledPointLightBinding {
            source: self.source,
            route,
            pulse: self.pulse,
            color_parameter,
        };
        if binding
            .resolve_with(|slot| parameters.get(slot.0).map(|p| &p.default))
            .is_none()
        {
            return invalid(
                format!("{path}.color_parameter"),
                "invalid default light color",
            );
        }
        Ok(binding)
    }
}

/// A compiled particle event link (host bindings HB9b): emitter indices, checked on reload.
#[derive(Debug, Serialize, Deserialize)]
struct EventLinkV4 {
    source: u32,
    trigger: aestra_core::EventTrigger,
    target: u32,
    count: u32,
    inherit: f32,
}

impl EventLinkV4 {
    fn decode(
        self,
        index: usize,
        emitters: usize,
    ) -> Result<aestra_runtime::CompiledEventLink, ArtifactError> {
        let path = format!("effect.event_links[{index}]");
        if self.source as usize >= emitters || self.target as usize >= emitters {
            return invalid(
                path,
                "an event link names an emitter the effect does not have",
            );
        }
        if self.count == 0
            || self.count > aestra_core::MAX_EVENT_LINK_COUNT
            || !self.inherit.is_finite()
            || !self.trigger.is_valid()
        {
            return invalid(
                path,
                "an event link's count or inherited velocity is out of range",
            );
        }
        Ok(aestra_runtime::CompiledEventLink {
            source: self.source as usize,
            trigger: self.trigger,
            target: self.target as usize,
            count: self.count,
            inherit: self.inherit,
        })
    }
}

/// A compiled effect-scale event route (event system E3): names and an emitter index, checked on
/// reload against the effect's declared inputs.
#[derive(Debug, Serialize, Deserialize)]
enum EventRouteV4 {
    InputSpawn {
        input: String,
        target: u32,
        count: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        position: Option<String>,
    },
    ParticleOutput {
        output: String,
        source: u32,
        trigger: aestra_core::EventTrigger,
        aggregation: aestra_core::EventAggregation,
    },
}

impl EventRouteV4 {
    fn encode(route: &aestra_runtime::CompiledEventRoute) -> Self {
        match route {
            aestra_runtime::CompiledEventRoute::InputSpawn(spawn) => Self::InputSpawn {
                input: spawn.input.clone(),
                target: spawn.target as u32,
                count: spawn.count,
                position: spawn.position.clone(),
            },
            aestra_runtime::CompiledEventRoute::ParticleOutput(route) => Self::ParticleOutput {
                output: route.output.clone(),
                source: route.source as u32,
                trigger: route.trigger,
                aggregation: route.aggregation,
            },
        }
    }

    fn decode(
        self,
        index: usize,
        emitters: usize,
        inputs: &[aestra_core::EventDefinition],
        outputs: &[aestra_core::EventDefinition],
    ) -> Result<aestra_runtime::CompiledEventRoute, ArtifactError> {
        let path = format!("effect.event_routes[{index}]");
        let (input, target, count, position) = match self {
            Self::InputSpawn {
                input,
                target,
                count,
                position,
            } => (input, target, count, position),
            Self::ParticleOutput {
                output,
                source,
                trigger,
                aggregation,
            } => {
                if !outputs.iter().any(|definition| definition.name == output) {
                    return invalid(
                        path,
                        "an output route names an output the effect does not declare",
                    );
                }
                let limit = aggregation.limit();
                if source as usize >= emitters
                    || !trigger.is_valid()
                    || limit == 0
                    || limit > aestra_core::MAX_OUTPUTS_PER_TICK
                {
                    return invalid(
                        path,
                        "an output route's emitter or aggregation is out of range",
                    );
                }
                return Ok(aestra_runtime::CompiledEventRoute::ParticleOutput(
                    aestra_runtime::CompiledParticleOutput {
                        output,
                        source: source as usize,
                        trigger,
                        aggregation,
                    },
                ));
            }
        };
        let Some(definition) = inputs.iter().find(|definition| definition.name == input) else {
            return invalid(
                path,
                "an input route names an input the effect does not declare",
            );
        };
        if target as usize >= emitters || count == 0 || count > aestra_core::MAX_EVENT_LINK_COUNT {
            return invalid(path, "an input route's emitter or count is out of range");
        }
        if let Some(field) = &position
            && !definition.fields.iter().any(|candidate| {
                &candidate.name == field
                    && candidate.field_type == aestra_core::EventFieldType::Vec3
            })
        {
            return invalid(
                path,
                "an input route's position is not a vec3 field of its input",
            );
        }
        Ok(aestra_runtime::CompiledEventRoute::InputSpawn(
            aestra_runtime::CompiledInputSpawn {
                input,
                target: target as usize,
                count,
                position,
            },
        ))
    }
}

/// A quality tier (fluid F12): see [`aestra_runtime::QualityTier`].
#[derive(Debug, Serialize, Deserialize)]
struct TierV4 {
    name: String,
    resolution: f32,
    iterations: f32,
    presentation: f32,
    particles: f32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum SeekModeV1 {
    StatelessDirect,
    CheckpointRestore,
    RestartReplay,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum SimulationClassV1 {
    Analytic,
    Stateful,
    Staged,
}

#[derive(Debug, Serialize, Deserialize)]
struct AssetV1 {
    source: AssetId,
    name: String,
    kind: AssetKind,
    path: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct FlipbookV1 {
    source: AssetId,
    name: String,
    texture: AssetId,
    frames: Vec<UvRect>,
    frame_rate: f32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    frame_ends: Vec<f32>,
    looping: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct MaterialV1 {
    source: MaterialId,
    name: String,
    blend: BlendMode,
    softness: ExpressionV1<f32>,
    color: MaterialColorV1,
    texture: Option<AssetId>,
    uv: UvRect,
}

/// Semantic programs keep their own versioned RON schema inside the compiled artifact envelope.
/// This avoids duplicating the complete typed expression DAG in the artifact codec while keeping
/// it engine-neutral and independently migratable.
#[derive(Debug, Serialize, Deserialize)]
struct SemanticMaterialProgramV2 {
    ron: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct SemanticMaterialInstanceV2 {
    ron: String,
}

#[derive(Debug, Serialize, Deserialize)]
enum MaterialColorV1 {
    ParticleColor,
    Value(ExpressionV1<[f32; 4]>),
}

#[derive(Debug, Serialize, Deserialize)]
struct ParameterV1 {
    source: ParameterId,
    name: String,
    value_type: ValueType,
    default: RuntimeValueV1,
}

#[derive(Debug, Serialize, Deserialize)]
enum RuntimeValueV1 {
    Bool(bool),
    U32(u32),
    Scalar(f32),
    Vec2([f32; 2]),
    Vec3([f32; 3]),
    Vec3Range(Vec3Range),
    Vec3Curve(Vec3CurveV1),
    Vec4([f32; 4]),
    Text(String),
    Range(ScalarRange),
    Curve(CurveV1),
    Gradient(GradientV1),
    Shape(EmitterShape),
    Asset(AssetId),
    Material(MaterialId),
}

#[derive(Debug, Serialize, Deserialize)]
struct CurveV1 {
    keys: Vec<CurveKey>,
    #[serde(
        default,
        skip_serializing_if = "aestra_core::CurveInterpolation::is_default"
    )]
    interpolation: aestra_core::CurveInterpolation,
}

#[derive(Debug, Serialize, Deserialize)]
struct Vec3CurveV1 {
    curves: [CurveV1; 3],
}

#[derive(Debug, Serialize, Deserialize)]
struct GradientV1 {
    keys: Vec<ColorKey>,
}

#[derive(Debug, Serialize, Deserialize)]
enum ExpressionV1<T> {
    Constant(T),
    Parameter(u32),
    /// A host-field read by input-table slot (host bindings HB4; artifact v4).
    HostField(u32),
}

#[derive(Debug, Serialize, Deserialize)]
enum ScalarSourceV1 {
    Constant(ExpressionV1<f32>),
    RandomRange(ExpressionV1<ScalarRange>),
    Curve {
        value: ExpressionV1<CurveV1>,
        domain: PropertyEvaluationDomain,
    },
}

#[derive(Debug, Serialize, Deserialize)]
enum VectorSourceV1 {
    Constant(ExpressionV1<[f32; 3]>),
    RandomRange(ExpressionV1<Vec3Range>),
    Curve {
        value: ExpressionV1<Vec3CurveV1>,
        domain: PropertyEvaluationDomain,
    },
}

#[derive(Debug, Serialize, Deserialize)]
enum InstructionV1 {
    Emit {
        source: ModuleId,
        spawn_rate: ScalarSourceV1,
        burst_count: ExpressionV1<u32>,
    },
    SampleShape {
        source: ModuleId,
        shape: ExpressionV1<EmitterShape>,
    },
    Initialize {
        source: ModuleId,
        lifetime: ExpressionV1<ScalarRange>,
        speed: ExpressionV1<ScalarRange>,
        direction: ExpressionV1<[f32; 3]>,
        spread_degrees: ExpressionV1<f32>,
        angular_velocity: ExpressionV1<ScalarRange>,
        #[serde(
            default,
            skip_serializing_if = "aestra_core::VelocityDistribution::is_legacy"
        )]
        velocity_distribution: aestra_core::VelocityDistribution,
    },
    Motion {
        source: ModuleId,
        gravity: VectorSourceV1,
        drag: ScalarSourceV1,
        turbulence: ScalarSourceV1,
    },
    Appearance {
        source: ModuleId,
        size: ExpressionV1<CurveV1>,
        opacity: ExpressionV1<CurveV1>,
        color: ExpressionV1<GradientV1>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
struct ExecutionPlanV1 {
    emitter_update: Vec<InstructionV1>,
    particle_spawn: Vec<InstructionV1>,
    particle_update: Vec<InstructionV1>,
}

#[derive(Debug, Serialize, Deserialize)]
struct RendererPlanV1 {
    source: RendererId,
    material: MaterialId,
    kind: RendererPlanKindV1,
}

#[derive(Debug, Serialize, Deserialize)]
enum RendererPlanKindV1 {
    Sprite,
    Mesh {
        asset: AssetId,
    },
    Flipbook {
        flipbook: AssetId,
        time_source: FlipbookTimeSource,
        playback: FlipbookPlaybackMode,
        random_start: bool,
    },
    Ribbon {
        width: f32,
        #[serde(default = "aestra_core::default_ribbon_strand_count")]
        strand_count: u32,
    },
    Trail {
        width: f32,
        sample_interval: f32,
        lifetime: f32,
        max_points: u32,
        #[serde(default)]
        max_trails: u32,
        #[serde(default)]
        sampling: aestra_core::TrailSamplingMode,
        #[serde(default = "aestra_core::default_trail_sample_distance")]
        sample_distance: f32,
        #[serde(default = "aestra_core::default_trail_curve_tolerance")]
        curve_tolerance: f32,
        #[serde(default)]
        uv_mode: aestra_core::TrailUvMode,
        #[serde(default = "aestra_core::default_trail_tile_length")]
        tile_length: f32,
        #[serde(default)]
        end_cap: aestra_core::TrailEndCap,
    },
    Beam {
        start: [f32; 2],
        end: [f32; 2],
        width: f32,
    },
}

#[derive(Debug, Serialize, Deserialize)]
struct EmitterV1 {
    source: EmitterId,
    region: EmitterRegionId,
    name: String,
    enabled: bool,
    transform: EmitterTransform,
    start_time: f32,
    source_offset: f32,
    source_duration: f32,
    duration: f32,
    seed_index: u32,
    max_particles: u32,
    simulation_class: SimulationClassV1,
    /// Collision primitives resolved by the stateful backend (hybrid roadmap M10). Defaulted for
    /// artifacts baked before collision support, so older artifacts still decode.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    colliders: Vec<Collider>,
    /// The domain field this emitter follows (fluid F2b, v4 additive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    field_follow: Option<FieldFollowV4>,
    /// The domain emission list this emitter spawns from (fluid F10, v4 additive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    domain_spawn: Option<DomainSpawnV4>,
    /// Homing steering (host bindings HB7, v4 additive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    homing: Option<HomingV4>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    spatial_flow: Option<aestra_core::spatial_flow::SpatialFlow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    particle_sampling: Option<aestra_core::particle_sampling::ParticleSampling>,
    /// The host binding this emitter follows (host bindings HB7b, v4 additive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    attachment: Option<AttachmentV4>,
    execution: ExecutionPlanV1,
    renderers: Vec<RendererPlanV1>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    scene_outputs: Vec<SceneOutputV7>,
    /// Extension (plugin) renderers (extensible-stages M8). Defaulted for artifacts baked before
    /// extension-renderer support, so older artifacts still decode.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    extension_renderers: Vec<ExtensionRendererV1>,
    /// Plugin simulation stages lowered to Execution IR (extensible-stages M10; artifact v4).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    extension_stages: Vec<ExtensionStageV4>,
}

/// A baked extension (plugin) renderer (extensible-stages M8): the generic renderer-type + structural
/// material + self-describing payload, so a plugin renderer round-trips without a core plan variant.
#[derive(Debug, Serialize, Deserialize)]
struct ExtensionRendererV1 {
    source: RendererId,
    renderer_type: RendererTypeId,
    material: MaterialId,
    #[serde(default, skip_serializing_if = "PropertyBag::is_empty")]
    payload: PropertyBag,
}

#[derive(Debug, Serialize, Deserialize)]
struct EffectClipV1 {
    source_clip: EffectClipId,
    source: EffectAssetRef,
    start_time: f32,
    source_offset: f32,
    duration: f32,
    transform: EmitterTransform,
    seed: EffectClipSeed,
    parameter_overrides: Vec<ParameterOverrideV1>,
    /// Child bindings filled from this effect's slots (host bindings HB2; artifact v4).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    binding_forwards: Vec<BindingForwardV4>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ParameterOverrideV1 {
    source: ParameterId,
    slot: u32,
    value: RuntimeValueV1,
}

#[derive(Debug, Serialize, Deserialize)]
struct ChoreographyEventV1 {
    source: ChoreographyEventId,
    name: String,
    time: f32,
    payload: ChoreographyEventPayload,
}

#[derive(Debug, Serialize, Deserialize)]
struct ParticleLayoutV1 {
    attributes: Vec<ParticleAttributeV1>,
    transient_attributes: Vec<ParticleAttributeV1>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum ParticleAttributeV1 {
    Position,
    Velocity,
    Age,
    Lifetime,
    NormalizedAge,
    Rotation,
    AngularVelocity,
    Size,
    Color,
}

#[derive(Debug, Serialize, Deserialize)]
struct RequirementsV1 {
    max_particles: u64,
    renderers: Vec<RendererCapabilityV1>,
    gpu_simulation: bool,
    native_gpu_presentation: bool,
    /// Particles follow a GPU-simulated domain field (fluid F2b, v4 additive).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    gpu_fields: bool,
}

/// A compiled Follow Field reference (fluid F2b): the domain stage index, the field's layout, and
/// the strength. Checked against the decoded domains on reload.
#[derive(Debug, Serialize, Deserialize)]
struct FieldFollowV4 {
    stage: u32,
    resource: aestra_core::ResourceTypeId,
    dims: [u32; 3],
    components: u32,
    origin: [f32; 3],
    cell_size: f32,
    strength: f32,
    /// A staggered (MAC) field (fluid F4, additive).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    staggered: bool,
    /// A bricked field (fluid F7, additive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bricks: Option<v4::BrickLayoutV4>,
}

impl From<&aestra_runtime::CompiledFieldFollow> for FieldFollowV4 {
    fn from(follow: &aestra_runtime::CompiledFieldFollow) -> Self {
        Self {
            stage: follow.stage as u32,
            resource: follow.field.resource.clone(),
            dims: follow.field.dims,
            components: follow.field.components,
            origin: follow.field.origin,
            cell_size: follow.field.cell_size,
            strength: follow.strength,
            staggered: follow.field.staggered,
            bricks: follow.field.bricks.as_ref().map(v4::BrickLayoutV4::from),
        }
    }
}

/// A compiled Spawn From Domain reference (fluid F10): the domain stage index, its emission list,
/// and the inherited velocity. Checked against the decoded domains on reload.
#[derive(Debug, Serialize, Deserialize)]
struct DomainSpawnV4 {
    stage: u32,
    resource: aestra_core::ResourceTypeId,
    capacity: u32,
    inherit: f32,
}

impl From<&aestra_runtime::CompiledDomainSpawn> for DomainSpawnV4 {
    fn from(spawn: &aestra_runtime::CompiledDomainSpawn) -> Self {
        Self {
            stage: spawn.stage as u32,
            resource: spawn.emission.resource.clone(),
            capacity: spawn.emission.capacity,
            inherit: spawn.inherit,
        }
    }
}

/// A compiled emitter attachment (host bindings HB7b): the bound object's position field, and its
/// rotation field when the emitter inherits it.
#[derive(Debug, Serialize, Deserialize)]
struct AttachmentV4 {
    position: v4::HostFieldRefV4,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rotation: Option<v4::HostFieldRefV4>,
}

impl AttachmentV4 {
    fn encode(
        attachment: &aestra_runtime::CompiledAttachment,
        path: &str,
    ) -> Result<Self, ArtifactError> {
        Ok(Self {
            position: v4::HostFieldRefV4::encode(
                &attachment.position,
                &format!("{path}.position"),
            )?,
            rotation: attachment
                .rotation
                .as_ref()
                .map(|rotation| v4::HostFieldRefV4::encode(rotation, &format!("{path}.rotation")))
                .transpose()?,
        })
    }

    fn decode(
        self,
        path: &str,
        bindings: &[aestra_runtime::CompiledBinding],
    ) -> Result<aestra_runtime::CompiledAttachment, ArtifactError> {
        let position = self
            .position
            .decode(&format!("{path}.position"), bindings)?;
        let rotation = self
            .rotation
            .map(|rotation| rotation.decode(&format!("{path}.rotation"), bindings))
            .transpose()?;
        if position.field.as_str() != aestra_core::AESTRA_FIELD_POSITION
            || rotation.as_ref().is_some_and(|rotation| {
                rotation.field.as_str() != aestra_core::AESTRA_FIELD_ROTATION
            })
        {
            return invalid(
                path.to_string(),
                "an attachment reads a binding's position and rotation fields",
            );
        }
        Ok(aestra_runtime::CompiledAttachment { position, rotation })
    }
}

/// A compiled Homing module (host bindings HB7): how it steers and where its target comes from.
#[derive(Debug, Serialize, Deserialize)]
struct HomingV4 {
    speed: f32,
    acceleration: f32,
    turn_rate: f32,
    arrival_radius: f32,
    lost: aestra_core::HomingLostPolicy,
    target: [f32; 3],
    target_velocity: [f32; 3],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target_source: Option<v4::HostFieldRefV4>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    velocity_source: Option<v4::HostFieldRefV4>,
}

impl HomingV4 {
    fn encode(homing: &aestra_runtime::CompiledHoming, path: &str) -> Result<Self, ArtifactError> {
        let source = |source: &Option<aestra_runtime::CompiledHostFieldRef>, name: &str| {
            source
                .as_ref()
                .map(|source| v4::HostFieldRefV4::encode(source, &format!("{path}.{name}")))
                .transpose()
        };
        Ok(Self {
            speed: homing.config.speed,
            acceleration: homing.config.acceleration,
            turn_rate: homing.config.turn_rate,
            arrival_radius: homing.config.arrival_radius,
            lost: homing.config.lost,
            target: homing.target,
            target_velocity: homing.target_velocity,
            target_source: source(&homing.target_source, "target_source")?,
            velocity_source: source(&homing.velocity_source, "velocity_source")?,
        })
    }

    fn decode(
        self,
        path: &str,
        bindings: &[aestra_runtime::CompiledBinding],
    ) -> Result<aestra_runtime::CompiledHoming, ArtifactError> {
        let finite = [
            self.speed,
            self.acceleration,
            self.turn_rate,
            self.arrival_radius,
        ]
        .iter()
        .all(|value| value.is_finite() && *value >= 0.0)
            && self
                .target
                .iter()
                .chain(&self.target_velocity)
                .all(|value| value.is_finite());
        if !finite {
            return invalid(
                path.to_string(),
                "homing inputs must be finite and not negative",
            );
        }
        let source = |source: Option<v4::HostFieldRefV4>, name: &str| {
            source
                .map(|source| source.decode(&format!("{path}.{name}"), bindings))
                .transpose()
        };
        Ok(aestra_runtime::CompiledHoming {
            config: aestra_runtime::HomingConfig {
                speed: self.speed,
                acceleration: self.acceleration,
                turn_rate: self.turn_rate,
                arrival_radius: self.arrival_radius,
                lost: self.lost,
            },
            target: self.target,
            target_velocity: self.target_velocity,
            target_source: source(self.target_source, "target_source")?,
            velocity_source: source(self.velocity_source, "velocity_source")?,
        })
    }
}

impl DomainSpawnV4 {
    fn into_runtime(self) -> aestra_runtime::CompiledDomainSpawn {
        aestra_runtime::CompiledDomainSpawn {
            stage: self.stage as usize,
            emission: aestra_runtime::EmissionLayout {
                resource: self.resource,
                capacity: self.capacity,
            },
            inherit: self.inherit,
        }
    }
}

impl FieldFollowV4 {
    fn into_runtime(self) -> aestra_runtime::CompiledFieldFollow {
        aestra_runtime::CompiledFieldFollow {
            stage: self.stage as usize,
            field: aestra_runtime::FieldLayout {
                resource: self.resource,
                dims: self.dims,
                components: self.components,
                origin: self.origin,
                cell_size: self.cell_size,
                staggered: self.staggered,
                bricks: self.bricks.map(Into::into),
            },
            strength: self.strength,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
// Names are part of the serialized artifact contract.
#[allow(clippy::enum_variant_names)]
enum RendererCapabilityV1 {
    MeshParticles,
    SpriteParticles,
    FlipbookParticles,
    RibbonParticles,
}

#[derive(Debug, Serialize, Deserialize)]
struct SourceMapEntryV1 {
    source: ModuleId,
    emitter_index: u32,
    stage: RuntimeStageV1,
    instruction_index: u32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum RuntimeStageV1 {
    EmitterUpdate,
    ParticleSpawn,
    ParticleUpdate,
}

#[derive(Debug, Serialize, Deserialize)]
struct OptimizationStatsV1 {
    constant_expressions: u64,
    runtime_parameter_reads: u64,
    eliminated_attributes: u64,
    #[serde(default)]
    material_common_subexpressions: u64,
    #[serde(default)]
    material_specialized_parameter_reads: u64,
    #[serde(default)]
    material_pruned_static_branches: u64,
    #[serde(default)]
    material_pruned_features: u64,
    #[serde(default)]
    material_texture_samples_authored: u64,
    #[serde(default)]
    material_texture_samples_eliminated: u64,
    #[serde(default)]
    material_texture_samples_live: u64,
    #[serde(default)]
    material_function_calls_authored: u64,
    #[serde(default)]
    material_function_calls_eliminated: u64,
    #[serde(default)]
    material_function_calls_live: u64,
}

impl TryFrom<&CompiledEffect> for EffectV1 {
    type Error = ArtifactError;

    fn try_from(effect: &CompiledEffect) -> Result<Self, Self::Error> {
        Ok(Self {
            source: effect.source,
            name: effect.name.clone(),
            duration: effect.duration,
            playback_mode: effect.playback_mode,
            host_transform_track: effect
                .host_transform_track
                .as_ref()
                .map(|track| track.source().clone()),
            seek_mode: effect.seek_mode.into(),
            assets: effect.assets.iter().map(AssetV1::from).collect(),
            flipbooks: effect
                .flipbooks
                .iter()
                .enumerate()
                .map(|(index, flipbook)| FlipbookV1::encode(flipbook, index))
                .collect::<Result<_, _>>()?,
            materials: effect
                .materials
                .iter()
                .enumerate()
                .map(|(index, material)| MaterialV1::encode(material, index))
                .collect::<Result<_, _>>()?,
            material_programs: effect
                .material_programs
                .iter()
                .enumerate()
                .map(|(index, program)| SemanticMaterialProgramV2::encode(program, index))
                .collect::<Result<_, _>>()?,
            material_instances: effect
                .material_instances
                .iter()
                .enumerate()
                .map(|(index, instance)| SemanticMaterialInstanceV2::encode(instance, index))
                .collect::<Result<_, _>>()?,
            parameters: effect.parameters.iter().map(ParameterV1::from).collect(),
            bindings: effect.bindings.iter().map(BindingV4::from).collect(),
            extension_stages: effect
                .extension_stages
                .iter()
                .map(ExtensionStageV4::from)
                .collect(),
            host_fields: effect
                .host_fields
                .iter()
                .enumerate()
                .map(|(index, field)| HostFieldV4::encode(field, index))
                .collect::<Result<_, _>>()?,
            particle_layout: ParticleLayoutV1::from(&effect.particle_layout),
            emitters: effect
                .emitters
                .iter()
                .enumerate()
                .map(|(index, emitter)| EmitterV1::encode(emitter, index))
                .collect::<Result<_, _>>()?,
            effect_clips: effect
                .effect_clips
                .iter()
                .enumerate()
                .map(|(index, clip)| EffectClipV1::encode(clip, index))
                .collect::<Result<_, _>>()?,
            choreography_events: effect
                .choreography_events
                .iter()
                .map(ChoreographyEventV1::from)
                .collect(),
            event_links: effect
                .event_links
                .iter()
                .map(|link| EventLinkV4 {
                    source: link.source as u32,
                    trigger: link.trigger,
                    target: link.target as u32,
                    count: link.count,
                    inherit: link.inherit,
                })
                .collect(),
            event_routes: effect
                .event_routes
                .iter()
                .map(EventRouteV4::encode)
                .collect(),
            event_inputs: effect.event_inputs.clone(),
            event_outputs: effect.event_outputs.clone(),
            point_lights: effect
                .point_lights
                .iter()
                .enumerate()
                .map(|(i, light)| PointLightV6::encode(light, i))
                .collect::<Result<_, _>>()?,
            requirements: RequirementsV1::encode(&effect.requirements)?,
            max_particles: encode_u64(effect.max_particles, "effect.max_particles")?,
            source_map: effect
                .source_map
                .iter()
                .map(|(source, location)| SourceMapEntryV1::encode(*source, *location))
                .collect::<Result<_, _>>()?,
            optimizations: OptimizationStatsV1::encode(effect.optimizations)?,
            tier: (effect.tier != aestra_runtime::QualityTier::high()).then(|| TierV4 {
                name: effect.tier.name.clone(),
                resolution: effect.tier.resolution,
                iterations: effect.tier.iterations,
                presentation: effect.tier.presentation,
                particles: effect.tier.particles,
            }),
        })
    }
}

impl TryFrom<EffectV1> for CompiledEffect {
    type Error = ArtifactError;

    fn try_from(effect: EffectV1) -> Result<Self, Self::Error> {
        require_finite_positive(effect.duration, "effect.duration")?;
        let tier = match effect.tier {
            None => aestra_runtime::QualityTier::high(),
            Some(tier) => {
                let tier = aestra_runtime::QualityTier {
                    name: tier.name,
                    resolution: tier.resolution,
                    iterations: tier.iterations,
                    presentation: tier.presentation,
                    particles: tier.particles,
                };
                if let Err(message) = tier.validate() {
                    return invalid("effect.tier", message);
                }
                tier
            }
        };
        let parameters = effect
            .parameters
            .into_iter()
            .enumerate()
            .map(|(index, parameter)| parameter.decode(index))
            .collect::<Result<Vec<_>, _>>()?;
        let mut parameter_slots = BTreeMap::new();
        for (index, parameter) in parameters.iter().enumerate() {
            if parameter_slots
                .insert(parameter.source, ParameterSlot(index))
                .is_some()
            {
                return invalid(
                    format!("effect.parameters[{index}].source"),
                    "duplicate parameter identity",
                );
            }
        }

        let bindings = effect
            .bindings
            .into_iter()
            .enumerate()
            .map(|(index, binding)| binding.decode(index))
            .collect::<Result<Vec<_>, _>>()?;
        let mut binding_slots = BTreeMap::new();
        for (index, binding) in bindings.iter().enumerate() {
            if binding_slots
                .insert(binding.source, aestra_runtime::BindingSlot(index))
                .is_some()
            {
                return invalid(
                    format!("effect.bindings[{index}].source"),
                    "duplicate binding identity",
                );
            }
        }

        let host_fields = effect
            .host_fields
            .into_iter()
            .enumerate()
            .map(|(index, field)| field.decode(index, &bindings))
            .collect::<Result<Vec<_>, _>>()?;
        let inputs = InputTable {
            parameters: &parameters,
            host_fields: &host_fields,
            bindings: &bindings,
        };

        let materials = effect
            .materials
            .into_iter()
            .enumerate()
            .map(|(index, material)| material.decode(index, &inputs))
            .collect::<Result<_, _>>()?;
        let material_programs = effect
            .material_programs
            .into_iter()
            .enumerate()
            .map(|(index, program)| program.decode(index))
            .collect::<Result<Vec<_>, _>>()?;
        let material_instances = effect
            .material_instances
            .into_iter()
            .enumerate()
            .map(|(index, instance)| instance.decode(index))
            .collect::<Result<Vec<_>, _>>()?;
        let mut program_ids = BTreeSet::new();
        for (index, program) in material_programs.iter().enumerate() {
            if !program_ids.insert(program.id) {
                return invalid(
                    format!("effect.material_programs[{index}].id"),
                    "duplicate semantic material program identity",
                );
            }
        }
        let mut instance_ids = BTreeSet::new();
        for (index, instance) in material_instances.iter().enumerate() {
            if !instance_ids.insert(instance.id) {
                return invalid(
                    format!("effect.material_instances[{index}].id"),
                    "duplicate semantic material instance identity",
                );
            }
            if !program_ids.contains(&instance.program.id()) {
                return invalid(
                    format!("effect.material_instances[{index}].program"),
                    "semantic material instance references a program absent from the artifact",
                );
            }
            let program = material_programs
                .iter()
                .find(|program| program.id == instance.program.id())
                .expect("program identity was checked above");
            let report = instance.validate_against(program);
            if !report.is_valid() {
                return invalid(
                    format!("effect.material_instances[{index}]"),
                    report.to_string(),
                );
            }
        }
        let emitters: Vec<CompiledEmitter> = effect
            .emitters
            .into_iter()
            .enumerate()
            .map(|(index, emitter)| emitter.decode(index, &inputs))
            .collect::<Result<_, _>>()?;
        let extension_stages: Vec<aestra_runtime::CompiledExtensionStage> = effect
            .extension_stages
            .into_iter()
            .enumerate()
            .map(|(index, stage)| {
                stage.decode(&format!("effect.extension_stages[{index}]"), &bindings)
            })
            .collect::<Result<_, _>>()?;
        // A followed field must be one a decoded domain declares, exactly (fluid F2b).
        for (index, emitter) in emitters.iter().enumerate() {
            let Some(follow) = &emitter.field_follow else {
                continue;
            };
            let declared = extension_stages
                .get(follow.stage)
                .and_then(|stage| stage.block.field(&follow.field.resource));
            if declared != Some(&follow.field) {
                return invalid(
                    format!("effect.emitters[{index}].field_follow"),
                    "followed field is not declared by that domain",
                );
            }
            if !follow.field.supports_particle_follow() {
                return invalid(
                    format!("effect.emitters[{index}].field_follow"),
                    "Follow Field needs a dense, cell-centered XY field or an XYZ vector field",
                );
            }
        }
        // Likewise a spawned-from emission list (fluid F10).
        for (index, emitter) in emitters.iter().enumerate() {
            let Some(spawn) = &emitter.domain_spawn else {
                continue;
            };
            let declared = extension_stages
                .get(spawn.stage)
                .and_then(|stage| stage.block.emission(&spawn.emission.resource));
            if declared != Some(&spawn.emission) {
                return invalid(
                    format!("effect.emitters[{index}].domain_spawn"),
                    "emission list is not declared by that domain",
                );
            }
        }
        let effect_clips = effect
            .effect_clips
            .into_iter()
            .enumerate()
            .map(|(index, clip)| clip.decode(index, bindings.len()))
            .collect::<Result<_, _>>()?;
        let mut source_map = BTreeMap::new();
        for (index, entry) in effect.source_map.into_iter().enumerate() {
            let (source, location) = entry.decode(index)?;
            if source_map.insert(source, location).is_some() {
                return invalid(
                    format!("effect.source_map[{index}].source"),
                    "duplicate module identity",
                );
            }
        }

        let event_routes: Vec<_> = effect
            .event_routes
            .into_iter()
            .enumerate()
            .map(|(index, route)| {
                route.decode(
                    index,
                    emitters.len(),
                    &effect.event_inputs,
                    &effect.event_outputs,
                )
            })
            .collect::<Result<_, _>>()?;
        let point_lights: Vec<_> = effect
            .point_lights
            .into_iter()
            .enumerate()
            .map(|(index, light)| light.decode(index, &event_routes, &parameters))
            .collect::<Result<_, _>>()?;
        let event_links: Vec<_> = effect
            .event_links
            .into_iter()
            .enumerate()
            .map(|(index, link)| link.decode(index, emitters.len()))
            .collect::<Result<_, _>>()?;
        let mut distance_sources = BTreeMap::new();
        for (source, trigger) in event_links
            .iter()
            .map(|link| (link.source, link.trigger))
            .chain(event_routes.iter().filter_map(|route| match route {
                aestra_runtime::CompiledEventRoute::ParticleOutput(output) => {
                    Some((output.source, output.trigger))
                }
                _ => None,
            }))
        {
            if let Some(settings) = trigger.distance_settings()
                && distance_sources
                    .insert(source, settings)
                    .is_some_and(|previous| previous != settings)
            {
                return invalid(
                    "effect.event_links",
                    "distance routes sharing a source disagree",
                );
            }
        }
        let mut light_ids = BTreeSet::new();
        let mut light_routes = BTreeSet::new();
        for (index, light) in point_lights.iter().enumerate() {
            if !light_ids.insert(light.source) || !light_routes.insert(light.route) {
                return invalid(
                    format!("effect.point_lights[{index}]"),
                    "duplicate light identity or route",
                );
            }
        }
        Ok(Self {
            source: effect.source,
            name: effect.name,
            duration: effect.duration,
            playback_mode: effect.playback_mode,
            host_transform_track: effect
                .host_transform_track
                .map(|track| {
                    aestra_runtime::CompiledHostTransformTrack::new(track)
                        .map(std::sync::Arc::new)
                        .map_err(|error| ArtifactError::InvalidData {
                            path: "effect.host_transform_track".into(),
                            message: error.to_string(),
                        })
                })
                .transpose()?,
            seek_mode: effect.seek_mode.into(),
            assets: effect.assets.into_iter().map(CompiledAsset::from).collect(),
            flipbooks: effect
                .flipbooks
                .into_iter()
                .enumerate()
                .map(|(index, flipbook)| flipbook.decode(index))
                .collect::<Result<_, _>>()?,
            materials,
            material_programs,
            material_instances,
            parameters,
            parameter_slots,
            bindings,
            binding_slots,
            host_fields,
            particle_layout: effect.particle_layout.into(),
            event_links,
            event_routes,
            point_lights,
            emitters,
            extension_stages,
            effect_clips,
            choreography_events: effect
                .choreography_events
                .into_iter()
                .enumerate()
                .map(|(index, event)| event.decode(index))
                .collect::<Result<_, _>>()?,
            event_inputs: effect.event_inputs,
            event_outputs: effect.event_outputs,
            requirements: effect.requirements.decode()?,
            max_particles: decode_usize(effect.max_particles, "effect.max_particles")?,
            source_map,
            optimizations: effect.optimizations.decode()?,
            tier,
        })
    }
}

impl From<SimulationSeekMode> for SeekModeV1 {
    fn from(value: SimulationSeekMode) -> Self {
        match value {
            SimulationSeekMode::StatelessDirect => Self::StatelessDirect,
            SimulationSeekMode::CheckpointRestore => Self::CheckpointRestore,
            SimulationSeekMode::RestartReplay => Self::RestartReplay,
        }
    }
}

impl From<SeekModeV1> for SimulationSeekMode {
    fn from(value: SeekModeV1) -> Self {
        match value {
            SeekModeV1::StatelessDirect => Self::StatelessDirect,
            SeekModeV1::CheckpointRestore => Self::CheckpointRestore,
            SeekModeV1::RestartReplay => Self::RestartReplay,
        }
    }
}

impl From<SimulationClass> for SimulationClassV1 {
    fn from(value: SimulationClass) -> Self {
        match value {
            SimulationClass::Analytic => Self::Analytic,
            SimulationClass::Stateful => Self::Stateful,
            SimulationClass::Staged => Self::Staged,
        }
    }
}

impl From<SimulationClassV1> for SimulationClass {
    fn from(value: SimulationClassV1) -> Self {
        match value {
            SimulationClassV1::Analytic => Self::Analytic,
            SimulationClassV1::Stateful => Self::Stateful,
            SimulationClassV1::Staged => Self::Staged,
        }
    }
}

impl From<&CompiledAsset> for AssetV1 {
    fn from(asset: &CompiledAsset) -> Self {
        Self {
            source: asset.source,
            name: asset.name.clone(),
            kind: asset.kind,
            path: asset.path.clone(),
        }
    }
}

impl From<AssetV1> for CompiledAsset {
    fn from(asset: AssetV1) -> Self {
        Self {
            source: asset.source,
            name: asset.name,
            kind: asset.kind,
            path: asset.path,
        }
    }
}

impl FlipbookV1 {
    fn encode(flipbook: &CompiledFlipbook, index: usize) -> Result<Self, ArtifactError> {
        Self::validate_timing(&flipbook.frame_ends, flipbook.frames.len(), index)?;
        Ok(Self {
            source: flipbook.source,
            name: flipbook.name.clone(),
            texture: flipbook.texture,
            frames: flipbook.frames.clone(),
            frame_rate: flipbook.frame_rate,
            frame_ends: flipbook.frame_ends.clone(),
            looping: flipbook.looping,
        })
    }

    fn validate_timing(ends: &[f32], frames: usize, index: usize) -> Result<(), ArtifactError> {
        if !aestra_core::valid_flipbook_frame_end_times(ends, frames) {
            return Err(ArtifactError::InvalidData {
                path: format!("effect.flipbooks[{index}].frame_ends"),
                message: "expected one increasing finite boundary per frame".into(),
            });
        }
        Ok(())
    }

    fn decode(self, index: usize) -> Result<CompiledFlipbook, ArtifactError> {
        require_finite_positive(
            self.frame_rate,
            format!("effect.flipbooks[{index}].frame_rate"),
        )?;
        Self::validate_timing(&self.frame_ends, self.frames.len(), index)?;
        Ok(CompiledFlipbook {
            source: self.source,
            name: self.name,
            texture: self.texture,
            frames: self.frames,
            frame_rate: self.frame_rate,
            frame_ends: self.frame_ends,
            looping: self.looping,
        })
    }
}

impl MaterialV1 {
    fn encode(material: &CompiledMaterial, index: usize) -> Result<Self, ArtifactError> {
        Ok(Self {
            source: material.source,
            name: material.name.clone(),
            blend: material.blend,
            softness: encode_expression(
                &material.softness,
                Clone::clone,
                format!("effect.materials[{index}].softness"),
            )?,
            color: match &material.color {
                MaterialColorPlan::ParticleColor => MaterialColorV1::ParticleColor,
                MaterialColorPlan::Value(value) => MaterialColorV1::Value(encode_expression(
                    value,
                    Clone::clone,
                    format!("effect.materials[{index}].color"),
                )?),
            },
            texture: material.texture,
            uv: material.uv,
        })
    }

    fn decode(
        self,
        index: usize,
        parameters: &InputTable<'_>,
    ) -> Result<CompiledMaterial, ArtifactError> {
        Ok(CompiledMaterial {
            source: self.source,
            name: self.name,
            blend: self.blend,
            softness: decode_expression(
                self.softness,
                Ok,
                parameters,
                ValueType::Scalar,
                format!("effect.materials[{index}].softness"),
            )?,
            color: match self.color {
                MaterialColorV1::ParticleColor => MaterialColorPlan::ParticleColor,
                MaterialColorV1::Value(value) => MaterialColorPlan::Value(decode_expression(
                    value,
                    Ok,
                    parameters,
                    ValueType::Vec4,
                    format!("effect.materials[{index}].color"),
                )?),
            },
            texture: self.texture,
            uv: self.uv,
        })
    }
}

impl SemanticMaterialProgramV2 {
    fn encode(program: &MaterialProgram, index: usize) -> Result<Self, ArtifactError> {
        let ron = program
            .to_pretty_ron()
            .map_err(|error| ArtifactError::InvalidData {
                path: format!("effect.material_programs[{index}]"),
                message: error.to_string(),
            })?;
        Ok(Self { ron })
    }

    fn decode(self, index: usize) -> Result<MaterialProgram, ArtifactError> {
        MaterialProgram::from_ron(&self.ron).map_err(|error| ArtifactError::InvalidData {
            path: format!("effect.material_programs[{index}]"),
            message: error.to_string(),
        })
    }
}

impl SemanticMaterialInstanceV2 {
    fn encode(instance: &MaterialInstance, index: usize) -> Result<Self, ArtifactError> {
        let report = instance.validate_structure();
        if !report.is_valid() {
            return invalid(
                format!("effect.material_instances[{index}]"),
                report.to_string(),
            );
        }
        let ron = ron::ser::to_string(instance)?;
        Ok(Self { ron })
    }

    fn decode(self, index: usize) -> Result<MaterialInstance, ArtifactError> {
        let instance = ron::de::from_str::<MaterialInstance>(&self.ron)?;
        let report = instance.validate_structure();
        if !report.is_valid() {
            return invalid(
                format!("effect.material_instances[{index}]"),
                report.to_string(),
            );
        }
        Ok(instance)
    }
}

impl From<&CompiledParameter> for ParameterV1 {
    fn from(parameter: &CompiledParameter) -> Self {
        Self {
            source: parameter.source,
            name: parameter.name.clone(),
            value_type: parameter.value_type,
            default: RuntimeValueV1::from(&parameter.default),
        }
    }
}

impl ParameterV1 {
    fn decode(self, index: usize) -> Result<CompiledParameter, ArtifactError> {
        let default = self
            .default
            .decode(format!("effect.parameters[{index}].default"))?;
        if default.value_type() != self.value_type {
            return invalid(
                format!("effect.parameters[{index}].default"),
                format!(
                    "declared {:?} but the default is {:?}",
                    self.value_type,
                    default.value_type()
                ),
            );
        }
        Ok(CompiledParameter {
            source: self.source,
            name: self.name,
            value_type: self.value_type,
            default,
        })
    }
}

impl From<&RuntimeValue> for RuntimeValueV1 {
    fn from(value: &RuntimeValue) -> Self {
        match value {
            RuntimeValue::Bool(value) => Self::Bool(*value),
            RuntimeValue::U32(value) => Self::U32(*value),
            RuntimeValue::Scalar(value) => Self::Scalar(*value),
            RuntimeValue::Vec2(value) => Self::Vec2(*value),
            RuntimeValue::Vec3(value) => Self::Vec3(*value),
            RuntimeValue::Vec3Range(value) => Self::Vec3Range(*value),
            RuntimeValue::Vec3Curve(value) => Self::Vec3Curve(Vec3CurveV1::from(value)),
            RuntimeValue::Vec4(value) => Self::Vec4(*value),
            RuntimeValue::Text(value) => Self::Text(value.clone()),
            RuntimeValue::Range(value) => Self::Range(*value),
            RuntimeValue::Curve(value) => Self::Curve(CurveV1::from(value)),
            RuntimeValue::Gradient(value) => Self::Gradient(GradientV1::from(value)),
            RuntimeValue::Shape(value) => Self::Shape(*value),
            RuntimeValue::Asset(value) => Self::Asset(*value),
            RuntimeValue::Material(value) => Self::Material(*value),
        }
    }
}

impl RuntimeValueV1 {
    fn decode(self, path: impl Into<String>) -> Result<RuntimeValue, ArtifactError> {
        let path = path.into();
        Ok(match self {
            Self::Bool(value) => RuntimeValue::Bool(value),
            Self::U32(value) => RuntimeValue::U32(value),
            Self::Scalar(value) => {
                require_finite(value, &path)?;
                RuntimeValue::Scalar(value)
            }
            Self::Vec2(value) => {
                require_finite_slice(&value, &path)?;
                RuntimeValue::Vec2(value)
            }
            Self::Vec3(value) => {
                require_finite_slice(&value, &path)?;
                RuntimeValue::Vec3(value)
            }
            Self::Vec3Range(value) => {
                require_finite_slice(&value.min, &path)?;
                require_finite_slice(&value.max, &path)?;
                RuntimeValue::Vec3Range(value)
            }
            Self::Vec3Curve(value) => RuntimeValue::Vec3Curve(value.decode(&path)?),
            Self::Vec4(value) => {
                require_finite_slice(&value, &path)?;
                RuntimeValue::Vec4(value)
            }
            Self::Text(value) => RuntimeValue::Text(value),
            Self::Range(value) => {
                require_finite_slice(&[value.min, value.max], &path)?;
                RuntimeValue::Range(value)
            }
            Self::Curve(value) => RuntimeValue::Curve(value.decode(&path)?),
            Self::Gradient(value) => RuntimeValue::Gradient(value.decode(&path)?),
            Self::Shape(value) => RuntimeValue::Shape(value),
            Self::Asset(value) => RuntimeValue::Asset(value),
            Self::Material(value) => RuntimeValue::Material(value),
        })
    }
}

impl From<&CompiledCurve> for CurveV1 {
    fn from(curve: &CompiledCurve) -> Self {
        let mut keys = Vec::new();
        if let Some((time, value)) = curve.first() {
            keys.push(CurveKey::new(time, value));
            keys.extend(
                curve
                    .segments()
                    .iter()
                    .map(|segment| CurveKey::new(segment.end_time, segment.end_value)),
            );
        }
        Self {
            keys,
            interpolation: curve.interpolation(),
        }
    }
}

impl CurveV1 {
    fn decode(self, path: &str) -> Result<CompiledCurve, ArtifactError> {
        validate_curve_keys(&self.keys, path)?;
        let mut curve = Curve::new(self.keys);
        curve.interpolation = self.interpolation;
        Ok(CompiledCurve::compile(&curve))
    }
}

impl From<&CompiledVec3Curve> for Vec3CurveV1 {
    fn from(curve: &CompiledVec3Curve) -> Self {
        Self {
            curves: std::array::from_fn(|axis| CurveV1::from(&curve.curves[axis])),
        }
    }
}

impl Vec3CurveV1 {
    fn decode(self, path: &str) -> Result<CompiledVec3Curve, ArtifactError> {
        let [x, y, z] = self.curves;
        Ok(CompiledVec3Curve {
            curves: [
                x.decode(&format!("{path}.x"))?,
                y.decode(&format!("{path}.y"))?,
                z.decode(&format!("{path}.z"))?,
            ],
        })
    }
}

impl From<&CompiledGradient> for GradientV1 {
    fn from(gradient: &CompiledGradient) -> Self {
        let mut keys = Vec::new();
        if let Some((time, color)) = gradient.first() {
            keys.push(ColorKey::new(time, color));
            keys.extend(
                gradient
                    .segments()
                    .iter()
                    .map(|segment| ColorKey::new(segment.end_time, segment.end_color)),
            );
        }
        Self { keys }
    }
}

impl GradientV1 {
    fn decode(self, path: &str) -> Result<CompiledGradient, ArtifactError> {
        validate_gradient_keys(&self.keys, path)?;
        Ok(CompiledGradient::compile(&Gradient::new(self.keys)))
    }
}

/// What an expression may read when an artifact is decoded: the parameters, then the host fields
/// (host bindings HB4), in input-table order.
struct InputTable<'a> {
    parameters: &'a [CompiledParameter],
    host_fields: &'a [aestra_runtime::CompiledHostField],
    bindings: &'a [aestra_runtime::CompiledBinding],
}

fn encode_expression<T, U>(
    expression: &Expression<T>,
    map: impl FnOnce(&T) -> U,
    path: impl Into<String>,
) -> Result<ExpressionV1<U>, ArtifactError> {
    Ok(match expression {
        Expression::Constant(value) => ExpressionV1::Constant(map(value)),
        Expression::Parameter(slot) => ExpressionV1::Parameter(encode_u32(slot.0, path.into())?),
        Expression::HostField(slot) => ExpressionV1::HostField(encode_u32(slot.0, path.into())?),
    })
}

fn decode_expression<T, U>(
    expression: ExpressionV1<T>,
    map: impl FnOnce(T) -> Result<U, ArtifactError>,
    parameters: &InputTable<'_>,
    expected: ValueType,
    path: impl Into<String>,
) -> Result<Expression<U>, ArtifactError> {
    let path = path.into();
    Ok(match expression {
        ExpressionV1::Constant(value) => Expression::Constant(map(value)?),
        ExpressionV1::Parameter(slot) => {
            let slot = slot as usize;
            let Some(parameter) = parameters.parameters.get(slot) else {
                return invalid(path, format!("parameter slot {slot} is out of bounds"));
            };
            if parameter.value_type != expected {
                return invalid(
                    path,
                    format!(
                        "parameter slot {slot} has type {:?}; expected {expected:?}",
                        parameter.value_type
                    ),
                );
            }
            Expression::Parameter(ParameterSlot(slot))
        }
        ExpressionV1::HostField(slot) => {
            let slot = slot as usize;
            let Some(field) = slot
                .checked_sub(parameters.parameters.len())
                .and_then(|index| parameters.host_fields.get(index))
            else {
                return invalid(path, format!("host field slot {slot} is out of bounds"));
            };
            if field.source.value_type != expected {
                return invalid(
                    path,
                    format!(
                        "host field slot {slot} has type {:?}; expected {expected:?}",
                        field.source.value_type
                    ),
                );
            }
            Expression::HostField(aestra_runtime::HostFieldSlot(slot))
        }
    })
}

impl ScalarSourceV1 {
    fn encode(source: &ScalarSource, path: &str) -> Result<Self, ArtifactError> {
        Ok(match source {
            ScalarSource::Constant(value) => Self::Constant(encode_expression(
                value,
                Clone::clone,
                format!("{path}.constant"),
            )?),
            ScalarSource::RandomRange(value) => Self::RandomRange(encode_expression(
                value,
                Clone::clone,
                format!("{path}.random_range"),
            )?),
            ScalarSource::Curve { value, domain } => Self::Curve {
                value: encode_expression(
                    value,
                    |curve| CurveV1::from(curve),
                    format!("{path}.curve.value"),
                )?,
                domain: *domain,
            },
        })
    }

    fn decode(
        self,
        parameters: &InputTable<'_>,
        path: &str,
    ) -> Result<ScalarSource, ArtifactError> {
        Ok(match self {
            Self::Constant(value) => ScalarSource::Constant(decode_expression(
                value,
                |value| {
                    require_finite(value, path)?;
                    Ok(value)
                },
                parameters,
                ValueType::Scalar,
                format!("{path}.constant"),
            )?),
            Self::RandomRange(value) => ScalarSource::RandomRange(decode_expression(
                value,
                |value| {
                    require_finite_slice(&[value.min, value.max], path)?;
                    Ok(value)
                },
                parameters,
                ValueType::Range,
                format!("{path}.random_range"),
            )?),
            Self::Curve { value, domain } => ScalarSource::Curve {
                value: decode_expression(
                    value,
                    |value| value.decode(&format!("{path}.curve.value")),
                    parameters,
                    ValueType::Curve,
                    format!("{path}.curve.value"),
                )?,
                domain,
            },
        })
    }
}

impl VectorSourceV1 {
    fn encode(source: &VectorSource, path: &str) -> Result<Self, ArtifactError> {
        Ok(match source {
            VectorSource::Constant(value) => Self::Constant(encode_expression(
                value,
                Clone::clone,
                format!("{path}.constant"),
            )?),
            VectorSource::RandomRange(value) => Self::RandomRange(encode_expression(
                value,
                Clone::clone,
                format!("{path}.random_range"),
            )?),
            VectorSource::Curve { value, domain } => Self::Curve {
                value: encode_expression(
                    value,
                    |curve| Vec3CurveV1::from(curve),
                    format!("{path}.curve.value"),
                )?,
                domain: *domain,
            },
        })
    }

    fn decode(
        self,
        parameters: &InputTable<'_>,
        path: &str,
    ) -> Result<VectorSource, ArtifactError> {
        Ok(match self {
            Self::Constant(value) => VectorSource::Constant(decode_expression(
                value,
                |value| {
                    require_finite_slice(&value, path)?;
                    Ok(value)
                },
                parameters,
                ValueType::Vec3,
                format!("{path}.constant"),
            )?),
            Self::RandomRange(value) => VectorSource::RandomRange(decode_expression(
                value,
                |value| {
                    require_finite_slice(&value.min, path)?;
                    require_finite_slice(&value.max, path)?;
                    Ok(value)
                },
                parameters,
                ValueType::Vec3Range,
                format!("{path}.random_range"),
            )?),
            Self::Curve { value, domain } => VectorSource::Curve {
                value: decode_expression(
                    value,
                    |value| value.decode(&format!("{path}.curve.value")),
                    parameters,
                    ValueType::Vec3Curve,
                    format!("{path}.curve.value"),
                )?,
                domain,
            },
        })
    }
}

impl InstructionV1 {
    fn encode(instruction: &Instruction, path: &str) -> Result<Self, ArtifactError> {
        Ok(match instruction {
            Instruction::Emit {
                source,
                spawn_rate,
                burst_count,
            } => Self::Emit {
                source: *source,
                spawn_rate: ScalarSourceV1::encode(spawn_rate, &format!("{path}.spawn_rate"))?,
                burst_count: encode_expression(
                    burst_count,
                    Clone::clone,
                    format!("{path}.burst_count"),
                )?,
            },
            Instruction::SampleShape { source, shape } => Self::SampleShape {
                source: *source,
                shape: encode_expression(shape, Clone::clone, format!("{path}.shape"))?,
            },
            Instruction::Initialize {
                source,
                lifetime,
                speed,
                direction,
                spread_degrees,
                angular_velocity,
                velocity_distribution,
            } => Self::Initialize {
                source: *source,
                velocity_distribution: *velocity_distribution,
                lifetime: encode_expression(lifetime, Clone::clone, format!("{path}.lifetime"))?,
                speed: encode_expression(speed, Clone::clone, format!("{path}.speed"))?,
                direction: encode_expression(direction, Clone::clone, format!("{path}.direction"))?,
                spread_degrees: encode_expression(
                    spread_degrees,
                    Clone::clone,
                    format!("{path}.spread_degrees"),
                )?,
                angular_velocity: encode_expression(
                    angular_velocity,
                    Clone::clone,
                    format!("{path}.angular_velocity"),
                )?,
            },
            Instruction::Motion {
                source,
                gravity,
                drag,
                turbulence,
            } => Self::Motion {
                source: *source,
                gravity: VectorSourceV1::encode(gravity, &format!("{path}.gravity"))?,
                drag: ScalarSourceV1::encode(drag, &format!("{path}.drag"))?,
                turbulence: ScalarSourceV1::encode(turbulence, &format!("{path}.turbulence"))?,
            },
            Instruction::Appearance {
                source,
                size,
                opacity,
                color,
            } => Self::Appearance {
                source: *source,
                size: encode_expression(
                    size,
                    |curve| CurveV1::from(curve),
                    format!("{path}.size"),
                )?,
                opacity: encode_expression(
                    opacity,
                    |curve| CurveV1::from(curve),
                    format!("{path}.opacity"),
                )?,
                color: encode_expression(
                    color,
                    |gradient| GradientV1::from(gradient),
                    format!("{path}.color"),
                )?,
            },
        })
    }

    fn decode(self, parameters: &InputTable<'_>, path: &str) -> Result<Instruction, ArtifactError> {
        Ok(match self {
            Self::Emit {
                source,
                spawn_rate,
                burst_count,
            } => Instruction::Emit {
                source,
                spawn_rate: spawn_rate.decode(parameters, &format!("{path}.spawn_rate"))?,
                burst_count: decode_expression(
                    burst_count,
                    Ok,
                    parameters,
                    ValueType::U32,
                    format!("{path}.burst_count"),
                )?,
            },
            Self::SampleShape { source, shape } => Instruction::SampleShape {
                source,
                shape: decode_expression(
                    shape,
                    Ok,
                    parameters,
                    ValueType::Shape,
                    format!("{path}.shape"),
                )?,
            },
            Self::Initialize {
                source,
                lifetime,
                speed,
                direction,
                spread_degrees,
                angular_velocity,
                velocity_distribution,
            } => Instruction::Initialize {
                source,
                velocity_distribution,
                lifetime: decode_range_expression(
                    lifetime,
                    parameters,
                    &format!("{path}.lifetime"),
                )?,
                speed: decode_range_expression(speed, parameters, &format!("{path}.speed"))?,
                direction: decode_expression(
                    direction,
                    |value| {
                        require_finite_slice(&value, format!("{path}.direction"))?;
                        Ok(value)
                    },
                    parameters,
                    ValueType::Vec3,
                    format!("{path}.direction"),
                )?,
                spread_degrees: decode_expression(
                    spread_degrees,
                    |value| {
                        require_finite(value, format!("{path}.spread_degrees"))?;
                        Ok(value)
                    },
                    parameters,
                    ValueType::Scalar,
                    format!("{path}.spread_degrees"),
                )?,
                angular_velocity: decode_range_expression(
                    angular_velocity,
                    parameters,
                    &format!("{path}.angular_velocity"),
                )?,
            },
            Self::Motion {
                source,
                gravity,
                drag,
                turbulence,
            } => Instruction::Motion {
                source,
                gravity: gravity.decode(parameters, &format!("{path}.gravity"))?,
                drag: drag.decode(parameters, &format!("{path}.drag"))?,
                turbulence: turbulence.decode(parameters, &format!("{path}.turbulence"))?,
            },
            Self::Appearance {
                source,
                size,
                opacity,
                color,
            } => Instruction::Appearance {
                source,
                size: decode_expression(
                    size,
                    |value| value.decode(&format!("{path}.size")),
                    parameters,
                    ValueType::Curve,
                    format!("{path}.size"),
                )?,
                opacity: decode_expression(
                    opacity,
                    |value| value.decode(&format!("{path}.opacity")),
                    parameters,
                    ValueType::Curve,
                    format!("{path}.opacity"),
                )?,
                color: decode_expression(
                    color,
                    |value| value.decode(&format!("{path}.color")),
                    parameters,
                    ValueType::Gradient,
                    format!("{path}.color"),
                )?,
            },
        })
    }
}

fn decode_range_expression(
    expression: ExpressionV1<ScalarRange>,
    parameters: &InputTable<'_>,
    path: &str,
) -> Result<Expression<ScalarRange>, ArtifactError> {
    decode_expression(
        expression,
        |value| {
            require_finite_slice(&[value.min, value.max], path)?;
            Ok(value)
        },
        parameters,
        ValueType::Range,
        path,
    )
}

impl ExecutionPlanV1 {
    fn encode(plan: &ExecutionPlan, path: &str) -> Result<Self, ArtifactError> {
        Ok(Self {
            emitter_update: encode_instruction_stage(
                &plan.emitter_update,
                &format!("{path}.emitter_update"),
            )?,
            particle_spawn: encode_instruction_stage(
                &plan.particle_spawn,
                &format!("{path}.particle_spawn"),
            )?,
            particle_update: encode_instruction_stage(
                &plan.particle_update,
                &format!("{path}.particle_update"),
            )?,
        })
    }

    fn decode(
        self,
        parameters: &InputTable<'_>,
        path: &str,
    ) -> Result<ExecutionPlan, ArtifactError> {
        Ok(ExecutionPlan {
            emitter_update: decode_instruction_stage(
                self.emitter_update,
                parameters,
                &format!("{path}.emitter_update"),
            )?,
            particle_spawn: decode_instruction_stage(
                self.particle_spawn,
                parameters,
                &format!("{path}.particle_spawn"),
            )?,
            particle_update: decode_instruction_stage(
                self.particle_update,
                parameters,
                &format!("{path}.particle_update"),
            )?,
        })
    }
}

fn encode_instruction_stage(
    instructions: &[Instruction],
    path: &str,
) -> Result<Vec<InstructionV1>, ArtifactError> {
    instructions
        .iter()
        .enumerate()
        .map(|(index, instruction)| InstructionV1::encode(instruction, &format!("{path}[{index}]")))
        .collect()
}

fn decode_instruction_stage(
    instructions: Vec<InstructionV1>,
    parameters: &InputTable<'_>,
    path: &str,
) -> Result<Vec<Instruction>, ArtifactError> {
    instructions
        .into_iter()
        .enumerate()
        .map(|(index, instruction)| instruction.decode(parameters, &format!("{path}[{index}]")))
        .collect()
}

impl From<&RendererPlan> for RendererPlanV1 {
    fn from(renderer: &RendererPlan) -> Self {
        Self {
            source: renderer.source,
            material: renderer.material,
            kind: match renderer.kind {
                RendererPlanKind::Sprite => RendererPlanKindV1::Sprite,
                RendererPlanKind::Beam { start, end, width } => {
                    RendererPlanKindV1::Beam { start, end, width }
                }
                RendererPlanKind::Mesh { asset } => RendererPlanKindV1::Mesh { asset },
                RendererPlanKind::Ribbon {
                    width,
                    strand_count,
                } => RendererPlanKindV1::Ribbon {
                    width,
                    strand_count,
                },
                RendererPlanKind::Trail {
                    width,
                    sample_interval,
                    lifetime,
                    max_points,
                    max_trails,
                    sampling,
                    sample_distance,
                    curve_tolerance,
                    uv_mode,
                    tile_length,
                    end_cap,
                } => RendererPlanKindV1::Trail {
                    width,
                    sample_interval,
                    lifetime,
                    max_points,
                    max_trails,
                    sampling,
                    sample_distance,
                    curve_tolerance,
                    uv_mode,
                    tile_length,
                    end_cap,
                },
                RendererPlanKind::Flipbook {
                    flipbook,
                    time_source,
                    playback,
                    random_start,
                } => RendererPlanKindV1::Flipbook {
                    flipbook,
                    time_source,
                    playback,
                    random_start,
                },
            },
        }
    }
}

impl From<RendererPlanV1> for RendererPlan {
    fn from(renderer: RendererPlanV1) -> Self {
        Self {
            source: renderer.source,
            material: renderer.material,
            kind: match renderer.kind {
                RendererPlanKindV1::Sprite => RendererPlanKind::Sprite,
                RendererPlanKindV1::Beam { start, end, width } => {
                    RendererPlanKind::Beam { start, end, width }
                }
                RendererPlanKindV1::Mesh { asset } => RendererPlanKind::Mesh { asset },
                RendererPlanKindV1::Ribbon {
                    width,
                    strand_count,
                } => RendererPlanKind::Ribbon {
                    width,
                    strand_count,
                },
                RendererPlanKindV1::Trail {
                    width,
                    sample_interval,
                    lifetime,
                    max_points,
                    max_trails,
                    sampling,
                    sample_distance,
                    curve_tolerance,
                    uv_mode,
                    tile_length,
                    end_cap,
                } => RendererPlanKind::Trail {
                    width,
                    sample_interval,
                    lifetime,
                    max_points,
                    max_trails,
                    sampling,
                    sample_distance,
                    curve_tolerance,
                    uv_mode,
                    tile_length,
                    end_cap,
                },
                RendererPlanKindV1::Flipbook {
                    flipbook,
                    time_source,
                    playback,
                    random_start,
                } => RendererPlanKind::Flipbook {
                    flipbook,
                    time_source,
                    playback,
                    random_start,
                },
            },
        }
    }
}

impl EmitterV1 {
    fn encode(emitter: &CompiledEmitter, index: usize) -> Result<Self, ArtifactError> {
        Ok(Self {
            source: emitter.source,
            region: emitter.region,
            name: emitter.name.clone(),
            enabled: emitter.enabled,
            transform: emitter.transform,
            start_time: emitter.start_time,
            source_offset: emitter.source_offset,
            source_duration: emitter.source_duration,
            duration: emitter.duration,
            seed_index: emitter.seed_index,
            max_particles: emitter.max_particles,
            simulation_class: emitter.simulation_class.into(),
            colliders: emitter.colliders.clone(),
            spatial_flow: emitter.spatial_flow,
            particle_sampling: emitter.particle_sampling,
            field_follow: emitter.field_follow.as_ref().map(FieldFollowV4::from),
            domain_spawn: emitter.domain_spawn.as_ref().map(DomainSpawnV4::from),
            homing: emitter
                .homing
                .as_ref()
                .map(|homing| HomingV4::encode(homing, &format!("effect.emitters[{index}].homing")))
                .transpose()?,
            attachment: emitter
                .attachment
                .as_ref()
                .map(|attachment| {
                    AttachmentV4::encode(
                        attachment,
                        &format!("effect.emitters[{index}].attachment"),
                    )
                })
                .transpose()?,
            execution: ExecutionPlanV1::encode(
                &emitter.execution,
                &format!("effect.emitters[{index}].execution"),
            )?,
            renderers: emitter.renderers.iter().map(RendererPlanV1::from).collect(),
            scene_outputs: emitter
                .scene_outputs
                .iter()
                .enumerate()
                .map(|(output_index, output)| {
                    SceneOutputV7::encode(
                        output,
                        &format!("effect.emitters[{index}].scene_outputs[{output_index}]"),
                    )
                })
                .collect::<Result<_, _>>()?,
            extension_renderers: emitter
                .extension_renderers
                .iter()
                .map(|renderer| ExtensionRendererV1 {
                    source: renderer.source,
                    renderer_type: renderer.renderer_type.clone(),
                    material: renderer.material,
                    payload: renderer.payload.clone(),
                })
                .collect(),
            extension_stages: emitter
                .extension_stages
                .iter()
                .map(ExtensionStageV4::from)
                .collect(),
        })
    }

    fn decode(
        self,
        index: usize,
        parameters: &InputTable<'_>,
    ) -> Result<CompiledEmitter, ArtifactError> {
        let path = format!("effect.emitters[{index}]");
        if self.particle_sampling.is_some_and(|s| !s.is_valid()) {
            return invalid(
                format!("{path}.particle_sampling"),
                "invalid particle sampling settings",
            );
        }
        if self.spatial_flow.is_some_and(|flow| !flow.is_valid())
            || (self.enabled
                && self.spatial_flow.is_some()
                && matches!(&self.simulation_class, SimulationClassV1::Analytic))
        {
            return invalid(
                format!("{path}.spatial_flow"),
                "invalid spatial flow settings",
            );
        }
        require_finite_non_negative(self.start_time, format!("{path}.start_time"))?;
        require_finite_non_negative(self.source_offset, format!("{path}.source_offset"))?;
        require_finite_positive(self.source_duration, format!("{path}.source_duration"))?;
        require_finite_positive(self.duration, format!("{path}.duration"))?;
        if self.max_particles == 0 {
            return invalid(format!("{path}.max_particles"), "must be greater than zero");
        }
        let execution = self
            .execution
            .decode(parameters, &format!("{path}.execution"))?;
        if self
            .particle_sampling
            .is_some_and(|s| s.directions != aestra_core::particle_sampling::SamplingMode::Legacy)
            && execution.particle_spawn.iter().any(|instruction| {
                matches!(
                    instruction,
                    aestra_runtime::Instruction::Initialize {
                        velocity_distribution: aestra_core::VelocityDistribution::LegacyCone,
                        ..
                    }
                )
            })
        {
            return invalid(
                format!("{path}.particle_sampling.directions"),
                "direction sampling requires an explicit velocity distribution",
            );
        }
        // The generic stage plan (extensible-stages M5) is derived from the execution plan; its
        // per-stage ids are deterministic from the emitter id + stage type, so the round trip retains
        // the same stage identities without storing them separately.
        let stages =
            aestra_runtime::CompiledLifecycleStages::from_execution_plan(&execution, self.source);
        let mut output_ids = BTreeSet::new();
        let scene_outputs = self
            .scene_outputs
            .into_iter()
            .enumerate()
            .map(|(index, output)| {
                let output_path = format!("{path}.scene_outputs[{index}]");
                let plan = output.decode(parameters.parameters, &output_path)?;
                if !output_ids.insert(plan.source) {
                    return invalid(output_path, "duplicate scene-output identity");
                }
                Ok(plan)
            })
            .collect::<Result<_, _>>()?;
        Ok(CompiledEmitter {
            source: self.source,
            region: self.region,
            name: self.name,
            enabled: self.enabled,
            transform: self.transform,
            start_time: self.start_time,
            source_offset: self.source_offset,
            source_duration: self.source_duration,
            duration: self.duration,
            seed_index: self.seed_index,
            max_particles: self.max_particles,
            simulation_class: self.simulation_class.into(),
            colliders: self.colliders,
            spatial_flow: self.spatial_flow,
            particle_sampling: self.particle_sampling,
            field_follow: self.field_follow.map(FieldFollowV4::into_runtime),
            domain_spawn: self.domain_spawn.map(DomainSpawnV4::into_runtime),
            homing: self
                .homing
                .map(|homing| homing.decode(&format!("{path}.homing"), parameters.bindings))
                .transpose()?,
            attachment: self
                .attachment
                .map(|attachment| {
                    attachment.decode(&format!("{path}.attachment"), parameters.bindings)
                })
                .transpose()?,
            stages,
            execution,
            renderers: self.renderers.into_iter().map(RendererPlan::from).collect(),
            scene_outputs,
            extension_renderers: self
                .extension_renderers
                .into_iter()
                .map(|renderer| aestra_runtime::CompiledExtensionRenderer {
                    source: renderer.source,
                    renderer_type: renderer.renderer_type,
                    material: renderer.material,
                    payload: renderer.payload,
                })
                .collect(),
            extension_stages: self
                .extension_stages
                .into_iter()
                .enumerate()
                .map(|(stage_index, stage)| {
                    stage.decode(
                        &format!("{path}.extension_stages[{stage_index}]"),
                        parameters.bindings,
                    )
                })
                .collect::<Result<_, _>>()?,
        })
    }
}

impl EffectClipV1 {
    fn encode(clip: &CompiledEffectClip, index: usize) -> Result<Self, ArtifactError> {
        Ok(Self {
            source_clip: clip.source_clip,
            source: clip.source,
            start_time: clip.start_time,
            source_offset: clip.source_offset,
            duration: clip.duration,
            transform: clip.transform,
            seed: clip.seed,
            parameter_overrides: clip
                .parameter_overrides
                .iter()
                .enumerate()
                .map(|(override_index, parameter)| {
                    ParameterOverrideV1::encode(parameter, index, override_index)
                })
                .collect::<Result<_, _>>()?,
            binding_forwards: clip
                .binding_forwards
                .iter()
                .enumerate()
                .map(|(forward_index, forward)| {
                    BindingForwardV4::encode(
                        forward,
                        &format!("effect.effect_clips[{index}].binding_forwards[{forward_index}]"),
                    )
                })
                .collect::<Result<_, _>>()?,
        })
    }

    fn decode(self, index: usize, bindings: usize) -> Result<CompiledEffectClip, ArtifactError> {
        let path = format!("effect.effect_clips[{index}]");
        require_finite_non_negative(self.start_time, format!("{path}.start_time"))?;
        require_finite_non_negative(self.source_offset, format!("{path}.source_offset"))?;
        require_finite_positive(self.duration, format!("{path}.duration"))?;
        Ok(CompiledEffectClip {
            source_clip: self.source_clip,
            source: self.source,
            start_time: self.start_time,
            source_offset: self.source_offset,
            duration: self.duration,
            transform: self.transform,
            seed: self.seed,
            parameter_overrides: self
                .parameter_overrides
                .into_iter()
                .enumerate()
                .map(|(override_index, parameter)| parameter.decode(index, override_index))
                .collect::<Result<_, _>>()?,
            binding_forwards: self
                .binding_forwards
                .into_iter()
                .enumerate()
                .map(|(forward_index, forward)| {
                    forward.decode(
                        &format!("{path}.binding_forwards[{forward_index}]"),
                        bindings,
                    )
                })
                .collect::<Result<_, _>>()?,
        })
    }
}

impl ParameterOverrideV1 {
    fn encode(
        parameter: &CompiledParameterOverride,
        clip_index: usize,
        override_index: usize,
    ) -> Result<Self, ArtifactError> {
        Ok(Self {
            source: parameter.source,
            slot: encode_u32(
                parameter.slot.0,
                format!(
                    "effect.effect_clips[{clip_index}].parameter_overrides[{override_index}].slot"
                ),
            )?,
            value: RuntimeValueV1::from(&parameter.value),
        })
    }

    fn decode(
        self,
        clip_index: usize,
        override_index: usize,
    ) -> Result<CompiledParameterOverride, ArtifactError> {
        let path =
            format!("effect.effect_clips[{clip_index}].parameter_overrides[{override_index}]");
        Ok(CompiledParameterOverride {
            source: self.source,
            slot: ParameterSlot(self.slot as usize),
            value: self.value.decode(format!("{path}.value"))?,
        })
    }
}

impl From<&CompiledChoreographyEvent> for ChoreographyEventV1 {
    fn from(event: &CompiledChoreographyEvent) -> Self {
        Self {
            source: event.source,
            name: event.name.clone(),
            time: event.time,
            payload: event.payload.clone(),
        }
    }
}

impl ChoreographyEventV1 {
    fn decode(self, index: usize) -> Result<CompiledChoreographyEvent, ArtifactError> {
        require_finite_non_negative(
            self.time,
            format!("effect.choreography_events[{index}].time"),
        )?;
        Ok(CompiledChoreographyEvent {
            source: self.source,
            name: self.name,
            time: self.time,
            payload: self.payload,
        })
    }
}

impl From<&ParticleLayout> for ParticleLayoutV1 {
    fn from(layout: &ParticleLayout) -> Self {
        Self {
            attributes: layout
                .attributes
                .iter()
                .copied()
                .map(ParticleAttributeV1::from)
                .collect(),
            transient_attributes: layout
                .transient_attributes
                .iter()
                .copied()
                .map(ParticleAttributeV1::from)
                .collect(),
        }
    }
}

impl From<ParticleLayoutV1> for ParticleLayout {
    fn from(layout: ParticleLayoutV1) -> Self {
        Self {
            attributes: layout
                .attributes
                .into_iter()
                .map(ParticleAttribute::from)
                .collect(),
            transient_attributes: layout
                .transient_attributes
                .into_iter()
                .map(ParticleAttribute::from)
                .collect(),
        }
    }
}

impl From<ParticleAttribute> for ParticleAttributeV1 {
    fn from(attribute: ParticleAttribute) -> Self {
        match attribute {
            ParticleAttribute::Position => Self::Position,
            ParticleAttribute::Velocity => Self::Velocity,
            ParticleAttribute::Age => Self::Age,
            ParticleAttribute::Lifetime => Self::Lifetime,
            ParticleAttribute::NormalizedAge => Self::NormalizedAge,
            ParticleAttribute::Rotation => Self::Rotation,
            ParticleAttribute::AngularVelocity => Self::AngularVelocity,
            ParticleAttribute::Size => Self::Size,
            ParticleAttribute::Color => Self::Color,
        }
    }
}

impl From<ParticleAttributeV1> for ParticleAttribute {
    fn from(attribute: ParticleAttributeV1) -> Self {
        match attribute {
            ParticleAttributeV1::Position => Self::Position,
            ParticleAttributeV1::Velocity => Self::Velocity,
            ParticleAttributeV1::Age => Self::Age,
            ParticleAttributeV1::Lifetime => Self::Lifetime,
            ParticleAttributeV1::NormalizedAge => Self::NormalizedAge,
            ParticleAttributeV1::Rotation => Self::Rotation,
            ParticleAttributeV1::AngularVelocity => Self::AngularVelocity,
            ParticleAttributeV1::Size => Self::Size,
            ParticleAttributeV1::Color => Self::Color,
        }
    }
}

impl RequirementsV1 {
    fn encode(requirements: &EffectRequirements) -> Result<Self, ArtifactError> {
        Ok(Self {
            max_particles: encode_u64(
                requirements.max_particles,
                "effect.requirements.max_particles",
            )?,
            renderers: requirements
                .renderers
                .iter()
                .copied()
                .map(RendererCapabilityV1::from)
                .collect(),
            gpu_simulation: requirements.gpu_simulation,
            native_gpu_presentation: requirements.native_gpu_presentation,
            gpu_fields: requirements.gpu_fields,
        })
    }

    fn decode(self) -> Result<EffectRequirements, ArtifactError> {
        Ok(EffectRequirements {
            max_particles: decode_usize(self.max_particles, "effect.requirements.max_particles")?,
            renderers: self
                .renderers
                .into_iter()
                .map(RendererCapability::from)
                .collect::<BTreeSet<_>>(),
            gpu_simulation: self.gpu_simulation,
            native_gpu_presentation: self.native_gpu_presentation,
            gpu_fields: self.gpu_fields,
        })
    }
}

impl From<RendererCapability> for RendererCapabilityV1 {
    fn from(capability: RendererCapability) -> Self {
        match capability {
            RendererCapability::MeshParticles => Self::MeshParticles,
            RendererCapability::RibbonParticles => Self::RibbonParticles,
            RendererCapability::SpriteParticles => Self::SpriteParticles,
            RendererCapability::FlipbookParticles => Self::FlipbookParticles,
        }
    }
}

impl From<RendererCapabilityV1> for RendererCapability {
    fn from(capability: RendererCapabilityV1) -> Self {
        match capability {
            RendererCapabilityV1::MeshParticles => Self::MeshParticles,
            RendererCapabilityV1::RibbonParticles => Self::RibbonParticles,
            RendererCapabilityV1::SpriteParticles => Self::SpriteParticles,
            RendererCapabilityV1::FlipbookParticles => Self::FlipbookParticles,
        }
    }
}

impl SourceMapEntryV1 {
    fn encode(source: ModuleId, location: IrLocation) -> Result<Self, ArtifactError> {
        Ok(Self {
            source,
            emitter_index: encode_u32(
                location.emitter_index,
                format!("effect.source_map[{source}].emitter_index"),
            )?,
            stage: location.stage.into(),
            instruction_index: encode_u32(
                location.instruction_index,
                format!("effect.source_map[{source}].instruction_index"),
            )?,
        })
    }

    fn decode(self, _index: usize) -> Result<(ModuleId, IrLocation), ArtifactError> {
        Ok((
            self.source,
            IrLocation {
                emitter_index: self.emitter_index as usize,
                stage: self.stage.into(),
                instruction_index: self.instruction_index as usize,
            },
        ))
    }
}

impl From<RuntimeStage> for RuntimeStageV1 {
    fn from(stage: RuntimeStage) -> Self {
        match stage {
            RuntimeStage::EmitterUpdate => Self::EmitterUpdate,
            RuntimeStage::ParticleSpawn => Self::ParticleSpawn,
            RuntimeStage::ParticleUpdate => Self::ParticleUpdate,
        }
    }
}

impl From<RuntimeStageV1> for RuntimeStage {
    fn from(stage: RuntimeStageV1) -> Self {
        match stage {
            RuntimeStageV1::EmitterUpdate => Self::EmitterUpdate,
            RuntimeStageV1::ParticleSpawn => Self::ParticleSpawn,
            RuntimeStageV1::ParticleUpdate => Self::ParticleUpdate,
        }
    }
}

impl OptimizationStatsV1 {
    fn encode(stats: OptimizationStats) -> Result<Self, ArtifactError> {
        Ok(Self {
            material_function_calls_authored: encode_u64(
                stats.material_function_calls_authored,
                "effect.optimizations.material_function_calls_authored",
            )?,
            material_function_calls_eliminated: encode_u64(
                stats.material_function_calls_eliminated,
                "effect.optimizations.material_function_calls_eliminated",
            )?,
            material_function_calls_live: encode_u64(
                stats.material_function_calls_live,
                "effect.optimizations.material_function_calls_live",
            )?,
            constant_expressions: encode_u64(
                stats.constant_expressions,
                "effect.optimizations.constant_expressions",
            )?,
            runtime_parameter_reads: encode_u64(
                stats.runtime_parameter_reads,
                "effect.optimizations.runtime_parameter_reads",
            )?,
            eliminated_attributes: encode_u64(
                stats.eliminated_attributes,
                "effect.optimizations.eliminated_attributes",
            )?,
            material_common_subexpressions: encode_u64(
                stats.material_common_subexpressions,
                "effect.optimizations.material_common_subexpressions",
            )?,
            material_specialized_parameter_reads: encode_u64(
                stats.material_specialized_parameter_reads,
                "effect.optimizations.material_specialized_parameter_reads",
            )?,
            material_pruned_static_branches: encode_u64(
                stats.material_pruned_static_branches,
                "effect.optimizations.material_pruned_static_branches",
            )?,
            material_pruned_features: encode_u64(
                stats.material_pruned_features,
                "effect.optimizations.material_pruned_features",
            )?,
            material_texture_samples_authored: encode_u64(
                stats.material_texture_samples_authored,
                "effect.optimizations.material_texture_samples_authored",
            )?,
            material_texture_samples_eliminated: encode_u64(
                stats.material_texture_samples_eliminated,
                "effect.optimizations.material_texture_samples_eliminated",
            )?,
            material_texture_samples_live: encode_u64(
                stats.material_texture_samples_live,
                "effect.optimizations.material_texture_samples_live",
            )?,
        })
    }

    fn decode(self) -> Result<OptimizationStats, ArtifactError> {
        Ok(OptimizationStats {
            material_function_calls_authored: decode_usize(
                self.material_function_calls_authored,
                "effect.optimizations.material_function_calls_authored",
            )?,
            material_function_calls_eliminated: decode_usize(
                self.material_function_calls_eliminated,
                "effect.optimizations.material_function_calls_eliminated",
            )?,
            material_function_calls_live: decode_usize(
                self.material_function_calls_live,
                "effect.optimizations.material_function_calls_live",
            )?,
            constant_expressions: decode_usize(
                self.constant_expressions,
                "effect.optimizations.constant_expressions",
            )?,
            runtime_parameter_reads: decode_usize(
                self.runtime_parameter_reads,
                "effect.optimizations.runtime_parameter_reads",
            )?,
            eliminated_attributes: decode_usize(
                self.eliminated_attributes,
                "effect.optimizations.eliminated_attributes",
            )?,
            material_common_subexpressions: decode_usize(
                self.material_common_subexpressions,
                "effect.optimizations.material_common_subexpressions",
            )?,
            material_specialized_parameter_reads: decode_usize(
                self.material_specialized_parameter_reads,
                "effect.optimizations.material_specialized_parameter_reads",
            )?,
            material_pruned_static_branches: decode_usize(
                self.material_pruned_static_branches,
                "effect.optimizations.material_pruned_static_branches",
            )?,
            material_pruned_features: decode_usize(
                self.material_pruned_features,
                "effect.optimizations.material_pruned_features",
            )?,
            material_texture_samples_authored: decode_usize(
                self.material_texture_samples_authored,
                "effect.optimizations.material_texture_samples_authored",
            )?,
            material_texture_samples_eliminated: decode_usize(
                self.material_texture_samples_eliminated,
                "effect.optimizations.material_texture_samples_eliminated",
            )?,
            material_texture_samples_live: decode_usize(
                self.material_texture_samples_live,
                "effect.optimizations.material_texture_samples_live",
            )?,
        })
    }
}

fn encode_u32(value: usize, path: impl Into<String>) -> Result<u32, ArtifactError> {
    u32::try_from(value).map_err(|_| ArtifactError::InvalidData {
        path: path.into(),
        message: format!("value {value} exceeds the artifact's 32-bit index range"),
    })
}

fn encode_u64(value: usize, path: impl Into<String>) -> Result<u64, ArtifactError> {
    u64::try_from(value).map_err(|_| ArtifactError::InvalidData {
        path: path.into(),
        message: format!("value {value} exceeds the artifact's 64-bit size range"),
    })
}

fn decode_usize(value: u64, path: impl Into<String>) -> Result<usize, ArtifactError> {
    usize::try_from(value).map_err(|_| ArtifactError::InvalidData {
        path: path.into(),
        message: format!("value {value} exceeds this runtime's addressable size range"),
    })
}

fn require_finite(value: f32, path: impl Into<String>) -> Result<(), ArtifactError> {
    if value.is_finite() {
        Ok(())
    } else {
        invalid(path, "must be finite")
    }
}

fn require_finite_slice(values: &[f32], path: impl Into<String>) -> Result<(), ArtifactError> {
    if values.iter().all(|value| value.is_finite()) {
        Ok(())
    } else {
        invalid(path, "all components must be finite")
    }
}

fn require_finite_non_negative(value: f32, path: impl Into<String>) -> Result<(), ArtifactError> {
    if value.is_finite() && value >= 0.0 {
        Ok(())
    } else {
        invalid(path, "must be finite and non-negative")
    }
}

fn require_finite_positive(value: f32, path: impl Into<String>) -> Result<(), ArtifactError> {
    if value.is_finite() && value > 0.0 {
        Ok(())
    } else {
        invalid(path, "must be finite and greater than zero")
    }
}

fn validate_curve_keys(keys: &[CurveKey], path: &str) -> Result<(), ArtifactError> {
    let mut previous = None;
    for (index, key) in keys.iter().enumerate() {
        require_finite_slice(&[key.time, key.value], format!("{path}.keys[{index}]"))?;
        if !(0.0..=1.0).contains(&key.time) {
            return invalid(
                format!("{path}.keys[{index}].time"),
                "must be between zero and one",
            );
        }
        if previous.is_some_and(|previous| key.time <= previous) {
            return invalid(
                format!("{path}.keys[{index}].time"),
                "must be strictly greater than the previous key time",
            );
        }
        previous = Some(key.time);
    }
    Ok(())
}

fn validate_gradient_keys(keys: &[ColorKey], path: &str) -> Result<(), ArtifactError> {
    let mut previous = None;
    for (index, key) in keys.iter().enumerate() {
        require_finite(key.time, format!("{path}.keys[{index}].time"))?;
        require_finite_slice(&key.color, format!("{path}.keys[{index}].color"))?;
        if !(0.0..=1.0).contains(&key.time) {
            return invalid(
                format!("{path}.keys[{index}].time"),
                "must be between zero and one",
            );
        }
        if previous.is_some_and(|previous| key.time <= previous) {
            return invalid(
                format!("{path}.keys[{index}].time"),
                "must be strictly greater than the previous key time",
            );
        }
        previous = Some(key.time);
    }
    Ok(())
}

fn invalid<T>(path: impl Into<String>, message: impl Into<String>) -> Result<T, ArtifactError> {
    Err(ArtifactError::InvalidData {
        path: path.into(),
        message: message.into(),
    })
}
