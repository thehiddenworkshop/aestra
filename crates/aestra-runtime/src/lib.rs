//! Engine-independent compiled effect contracts and deterministic CPU execution.

mod binding;
mod checkpoint;
mod compatibility;
mod host_transform;
mod input_events;
mod interface;
mod playback;
pub use playback::{PlaybackDriver, PlaybackHistoryPolicy};
mod project;
mod project_profile;
pub use project_profile::{ProjectInstanceProfile, ProjectProfile};
mod transform_context;
pub use project::{ProjectChoreographyEvent, ScheduledEffectInstance};
pub use transform_context::{HostTransformContext, InheritedHostTransform};
mod execution_ir;
mod grid_2d;
pub mod noise;
mod outputs;
mod particle_lights;
pub mod particle_sampling;
mod physics;
mod profile;
mod scene_outputs;
mod sdf;
pub mod spatial_flow;
mod staged;
mod stateful;
mod tier;
mod trace;
mod velocity;
pub use binding::*;
pub use execution_ir::{
    AESTRA_DOMAIN_HOST_INPUT, AESTRA_RESOURCE_FRAME, AESTRA_RESOURCE_HOST_BINDINGS,
    AESTRA_RESOURCE_PARTICLES, AESTRA_RESOURCE_STAGE_CONSTANTS, AESTRA_RESOURCE_WORLD_SDF,
    BrickLayout, ComputeOp, CopyOp, EmissionLayout, ExecutionBlock, ExecutionError, ExecutionOp,
    FieldLayout, FrameConstants, IDENTITY_AFFINE, IndirectDispatch, OutputEvent,
    ReferenceExecutionTrace, RepeatPolicy, ResourceAccess, ResourceAccessMode, ResourceDescriptor,
    ResourceLifetime, StageOutput, execute_reference, lower_stage_fused,
};
pub use grid_2d::{Grid2dChannels, Grid2dLayout, Grid2dLayoutError};
pub use host_transform::CompiledHostTransformTrack;
pub use input_events::{
    EmissionCutoffs, EventInputError, HostInputEvent, InputSpawnBurst, input_spawn_bursts,
    neutral_payload,
};
pub use interface::{
    CUE_CAMERA_SHAKE, CUE_PLAY_SOUND, CUE_SPAWN_CHILD_EFFECT, EffectInterface, EventChannel,
    INPUT_KILL, INPUT_RESTART, INPUT_STOP_EMITTING, InterfaceBinding, InterfaceEvent,
    InterfaceEventField, InterfaceField, InterfaceInput, InterfaceParameter,
    InterfaceWorldRequirement, field_label, world_label,
};
pub use outputs::*;
pub use particle_lights::*;
pub use physics::{MAX_PHYSICS_PROXIES, PhysicsProxy, PhysicsScene};
pub use scene_outputs::{
    CompiledPointLightBinding, LightBindingError, MAX_LIGHT_CURVE_KEYS, PointLightPulse,
    PointLightSample, TransientPointLight,
};
pub use sdf::*;
pub use staged::{
    StagedDispatch, StagedPass, StagedPlan, StagedPlanError, StagedResource,
    StagedResourceLifetime, diffuse_2d, diffuse_2d_step,
};
pub use stateful::{
    Collider, ColliderShape, HomingConfig, HomingLostPolicy, HomingRetire, HomingTarget,
    HomingTracker, MAX_COLLIDERS, ParticleEvent, ParticlePhysics, ParticleWorld, SpawnPlacement,
    SpawnShape, StatefulConfig, StatefulSimulation, TargetChange, steer_homing,
};
pub use tier::QualityTier;
pub use trace::{BindingRecorder, BindingTrace, trace_tick};
pub use velocity::sample_velocity_distribution;

pub use checkpoint::{
    CheckpointBackendId, CheckpointContext, CheckpointPolicy, CheckpointStore, SeekOrigin,
    SeekPlan, SeekQuality, SimulationClass, SimulationSeekMode, StoredCheckpoint,
    TemporalSemantics,
};
pub use compatibility::{
    BackendCapabilities, CompatibilityIssue, CompatibilityIssueCode, CompatibilityReport,
    CompatibilityTarget, EffectRequirements, RendererCapability,
};
pub use profile::{EffectProfile, EmitterProfile, ProfileValue, ProfileValueSource, TrailUsage};

#[cfg(test)]
use aestra_core::CurveKey;
use aestra_core::{
    AssetId, AssetKind, BlendMode, ChoreographyEventId, ChoreographyEventPayload, Curve,
    EffectAssetRef, EffectClipId, EffectClipSeed, EffectId, EffectPlaybackMode, EmitterId,
    EmitterShape, EmitterTransform, FlipbookPlaybackMode, FlipbookTimeSource, Gradient, MaterialId,
    ModuleId, ParameterId, PropertyEvaluationDomain, RendererId, ScalarRange, UvRect, Value,
    ValueType, Vec3Curve, Vec3Range,
    material::{MaterialInstance, MaterialProgram},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use thiserror::Error;

/// A logical particle field retained by the compiler for this effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ParticleAttribute {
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

/// Runtime particle storage selected from compiler attribute-liveness analysis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParticleLayout {
    pub attributes: Vec<ParticleAttribute>,
    pub transient_attributes: Vec<ParticleAttribute>,
}

/// The persistent + transient simulation state a stateful/staged emitter needs between ticks —
/// kept distinct from the 48-byte presentation ABI (`GpuParticle`) so simulation storage and
/// renderer storage never merge (hybrid roadmap M4 / §24). Analytic emitters need none: their state
/// is a closed-form function of time. Derived from the emitter's simulation class; the prototype
/// layout is a fixed set and is not persisted, since it is trivially derivable. A specialized,
/// per-module layout can be persisted later, once it stops being derivable.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SimulationStateLayout {
    /// Attributes carried from one tick to the next.
    pub persistent: Vec<ParticleAttribute>,
    /// Attributes recomputed each tick but kept out of the presentation ABI.
    pub transient: Vec<ParticleAttribute>,
}

impl SimulationStateLayout {
    /// The prototype persistent state for a stateful/staged emitter (hybrid roadmap M4): position,
    /// velocity, age, lifetime. SoA / specialized layouts are decided later by benchmark, not
    /// intuition — this is deliberately a simple fixed set for the first stateful backend.
    pub const STATEFUL_PROTOTYPE: [ParticleAttribute; 4] = [
        ParticleAttribute::Position,
        ParticleAttribute::Velocity,
        ParticleAttribute::Age,
        ParticleAttribute::Lifetime,
    ];

    /// Derives the simulation-state layout for an execution class. Analytic emitters get an empty
    /// layout, so analytic effects allocate no persistent state; stateful and staged emitters get
    /// the prototype persistent set.
    pub fn for_class(class: SimulationClass) -> Self {
        match class {
            SimulationClass::Analytic => Self::default(),
            SimulationClass::Stateful | SimulationClass::Staged => Self {
                persistent: Self::STATEFUL_PROTOTYPE.to_vec(),
                transient: Vec::new(),
            },
        }
    }

    /// Whether a persistent simulation-state buffer is required. `false` for analytic emitters.
    pub fn requires_state_buffer(&self) -> bool {
        !self.persistent.is_empty()
    }

    /// The number of `f32` components in one persistent state record — the GPU/CPU state stride. The
    /// prototype stateful layout (position, velocity, age, lifetime) is 8 floats.
    pub fn stride_floats(&self) -> u32 {
        self.persistent
            .iter()
            .map(|attribute| attribute.component_count())
            .sum()
    }
}

impl ParticleAttribute {
    /// The number of `f32` components this attribute occupies in a packed state buffer.
    pub fn component_count(self) -> u32 {
        match self {
            ParticleAttribute::Position | ParticleAttribute::Velocity => 3,
            ParticleAttribute::Color => 4,
            ParticleAttribute::Age
            | ParticleAttribute::Lifetime
            | ParticleAttribute::NormalizedAge
            | ParticleAttribute::Rotation
            | ParticleAttribute::AngularVelocity
            | ParticleAttribute::Size => 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ParameterSlot(pub usize);

/// A constant-folded value or an indexed runtime parameter read.
#[derive(Debug, Clone, PartialEq)]
pub enum Expression<T> {
    Constant(T),
    Parameter(ParameterSlot),
    /// A host binding field read (host bindings HB4), resolved from the same packed input table as
    /// parameters: host-field values follow the parameters, and fall back to the authored constant.
    HostField(HostFieldSlot),
}

impl<T> Expression<T> {
    pub fn constant(value: T) -> Self {
        Self::Constant(value)
    }

    pub fn parameter(slot: ParameterSlot) -> Self {
        Self::Parameter(slot)
    }

    pub fn constant_value(&self) -> Option<&T> {
        match self {
            Self::Constant(value) => Some(value),
            Self::Parameter(_) | Self::HostField(_) => None,
        }
    }
}

impl<T: RuntimeParameterValue> Expression<T> {
    /// Resolves a compiler expression against an instance's packed parameter table.
    pub fn resolve<'a>(&'a self, parameters: &'a [RuntimeValue]) -> &'a T {
        match self {
            Self::Constant(value) => value,
            Self::Parameter(slot) => T::from_runtime(
                parameters
                    .get(slot.0)
                    .expect("compiled parameter slot must exist"),
            )
            .expect("compiler guarantees expression parameter types"),
            Self::HostField(slot) => T::from_runtime(
                parameters
                    .get(slot.0)
                    .expect("compiled host field slot must exist"),
            )
            .expect("compiler guarantees host field types"),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CurveSegment {
    pub start_time: f32,
    pub end_time: f32,
    pub start_value: f32,
    pub end_value: f32,
}

/// Curve data stripped of authoring IDs and lowered into interpolation segments.
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledCurve {
    interpolation: aestra_core::CurveInterpolation,
    first: Option<(f32, f32)>,
    last_value: f32,
    segments: Vec<CurveSegment>,
}

impl CompiledCurve {
    pub fn compile(curve: &Curve) -> Self {
        Self {
            interpolation: curve.interpolation,
            first: curve
                .keys
                .first()
                .map(|key| (key.time, curve.output_value(key.value))),
            last_value: curve
                .keys
                .last()
                .map_or(0.0, |key| curve.output_value(key.value)),
            segments: curve
                .keys
                .windows(2)
                .map(|pair| CurveSegment {
                    start_time: pair[0].time,
                    end_time: pair[1].time,
                    start_value: curve.output_value(pair[0].value),
                    end_value: curve.output_value(pair[1].value),
                })
                .collect(),
        }
    }

    pub fn sample(&self, time: f32) -> f32 {
        self.sample_at(self.interpolation.normalized_sample_time(time))
    }

    pub fn interpolation(&self) -> aestra_core::CurveInterpolation {
        self.interpolation
    }

    /// Sample in authored time units (including effect-transform seconds).
    pub fn sample_at(&self, time: f32) -> f32 {
        let Some((first_time, first_value)) = self.first else {
            return 0.0;
        };
        if time <= first_time {
            return first_value;
        }
        if let Some(segment) = self.segments.get(
            self.segments
                .partition_point(|segment| segment.end_time < time),
        ) {
            if self.interpolation == aestra_core::CurveInterpolation::Step {
                return if time < segment.end_time {
                    segment.start_value
                } else {
                    segment.end_value
                };
            }
            let span = segment.end_time - segment.start_time;
            let span = if span > 0.0 { span } else { f32::EPSILON };
            let x = ((time - segment.start_time) / span).clamp(0.0, 1.0);
            return segment.start_value
                + (segment.end_value - segment.start_value) * self.interpolation.weight(x);
        }
        self.last_value
    }

    /// Integrates the normalized curve from zero through `time`.
    pub fn integral(&self, time: f32) -> f32 {
        let Some((first_time, first_value)) = self.first else {
            return 0.0;
        };
        let time = time.clamp(0.0, 1.0);
        let mut area = first_value * time.min(first_time);
        if time <= first_time {
            return area;
        }
        for segment in &self.segments {
            if time <= segment.start_time {
                break;
            }
            let span = segment.end_time - segment.start_time;
            let span = if span > 0.0 { span } else { f32::EPSILON };
            let x = ((time.min(segment.end_time) - segment.start_time) / span).clamp(0.0, 1.0);
            let delta = segment.end_value - segment.start_value;
            area +=
                span * (segment.start_value * x + delta * self.interpolation.integrated_weight(x));
            if time <= segment.end_time {
                return area;
            }
        }
        let last_time = self
            .segments
            .last()
            .map_or(first_time, |segment| segment.end_time);
        area + self.last_value * (time - last_time).max(0.0)
    }

    pub fn first(&self) -> Option<(f32, f32)> {
        self.first
    }

    pub fn last_value(&self) -> f32 {
        self.last_value
    }

    pub fn segments(&self) -> &[CurveSegment] {
        &self.segments
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompiledVec3Curve {
    pub curves: [CompiledCurve; 3],
}

impl CompiledVec3Curve {
    pub fn compile(curve: &Vec3Curve) -> Self {
        Self {
            curves: std::array::from_fn(|axis| CompiledCurve::compile(&curve.curves[axis])),
        }
    }

    pub fn sample(&self, time: f32) -> [f32; 3] {
        std::array::from_fn(|axis| self.curves[axis].sample(time))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct GradientSegment {
    pub start_time: f32,
    pub end_time: f32,
    pub start_color: [f32; 4],
    pub end_color: [f32; 4],
}

/// Gradient data stripped of authoring IDs and lowered into interpolation segments.
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledGradient {
    first: Option<(f32, [f32; 4])>,
    last_color: [f32; 4],
    segments: Vec<GradientSegment>,
}

impl CompiledGradient {
    pub fn compile(gradient: &Gradient) -> Self {
        Self {
            first: gradient.keys.first().map(|key| (key.time, key.color)),
            last_color: gradient.keys.last().map_or([1.0; 4], |key| key.color),
            segments: gradient
                .keys
                .windows(2)
                .map(|pair| GradientSegment {
                    start_time: pair[0].time,
                    end_time: pair[1].time,
                    start_color: pair[0].color,
                    end_color: pair[1].color,
                })
                .collect(),
        }
    }

    pub fn sample(&self, time: f32) -> [f32; 4] {
        let Some((first_time, first_color)) = self.first else {
            return [1.0; 4];
        };
        let time = time.clamp(0.0, 1.0);
        if time <= first_time {
            return first_color;
        }
        for segment in &self.segments {
            if time <= segment.end_time {
                let x = ((time - segment.start_time)
                    / (segment.end_time - segment.start_time).max(f32::EPSILON))
                .clamp(0.0, 1.0);
                return std::array::from_fn(|index| {
                    segment.start_color[index]
                        + (segment.end_color[index] - segment.start_color[index]) * x
                });
            }
        }
        self.last_color
    }

    pub fn first(&self) -> Option<(f32, [f32; 4])> {
        self.first
    }

    pub fn last_color(&self) -> [f32; 4] {
        self.last_color
    }

    pub fn segments(&self) -> &[GradientSegment] {
        &self.segments
    }
}

/// Runtime-ready parameter value. Curves and gradients are compiled on ingress.
#[derive(Debug, Clone, PartialEq)]
pub enum RuntimeValue {
    Bool(bool),
    U32(u32),
    Scalar(f32),
    Vec2([f32; 2]),
    Vec3([f32; 3]),
    Vec3Range(Vec3Range),
    Vec3Curve(CompiledVec3Curve),
    Vec4([f32; 4]),
    Text(String),
    Range(ScalarRange),
    Curve(CompiledCurve),
    Gradient(CompiledGradient),
    Shape(EmitterShape),
    Asset(AssetId),
    Material(MaterialId),
}

impl RuntimeValue {
    pub fn compile(value: &Value) -> Option<Self> {
        Some(match value {
            Value::Bool(value) => Self::Bool(*value),
            Value::U32(value) => Self::U32(*value),
            Value::Scalar(value) => Self::Scalar(*value),
            Value::Vec2(value) => Self::Vec2(*value),
            Value::Vec3(value) => Self::Vec3(*value),
            Value::Vec3Range(value) => Self::Vec3Range(*value),
            Value::Vec3Curve(value) => Self::Vec3Curve(CompiledVec3Curve::compile(value)),
            Value::Vec4(value) => Self::Vec4(*value),
            Value::Text(value) => Self::Text(value.clone()),
            Value::Range(value) => Self::Range(*value),
            Value::Curve(value) => Self::Curve(CompiledCurve::compile(value)),
            Value::Gradient(value) => Self::Gradient(CompiledGradient::compile(value)),
            Value::Shape(value) => Self::Shape(*value),
            Value::Parameter(_) => return None,
            Value::Asset(value) => Self::Asset(*value),
            Value::Material(value) => Self::Material(*value),
        })
    }

    pub fn value_type(&self) -> ValueType {
        match self {
            Self::Bool(_) => ValueType::Bool,
            Self::U32(_) => ValueType::U32,
            Self::Scalar(_) => ValueType::Scalar,
            Self::Vec2(_) => ValueType::Vec2,
            Self::Vec3(_) => ValueType::Vec3,
            Self::Vec3Range(_) => ValueType::Vec3Range,
            Self::Vec3Curve(_) => ValueType::Vec3Curve,
            Self::Vec4(_) => ValueType::Vec4,
            Self::Text(_) => ValueType::Text,
            Self::Range(_) => ValueType::Range,
            Self::Curve(_) => ValueType::Curve,
            Self::Gradient(_) => ValueType::Gradient,
            Self::Shape(_) => ValueType::Shape,
            Self::Asset(_) => ValueType::Asset,
            Self::Material(_) => ValueType::Material,
        }
    }
}

pub trait RuntimeParameterValue: Sized {
    fn from_runtime(value: &RuntimeValue) -> Option<&Self>;
}

macro_rules! runtime_parameter_value {
    ($type:ty, $variant:ident) => {
        impl RuntimeParameterValue for $type {
            fn from_runtime(value: &RuntimeValue) -> Option<&Self> {
                match value {
                    RuntimeValue::$variant(value) => Some(value),
                    _ => None,
                }
            }
        }
    };
}

runtime_parameter_value!(bool, Bool);
runtime_parameter_value!(u32, U32);
runtime_parameter_value!(f32, Scalar);
runtime_parameter_value!([f32; 2], Vec2);
runtime_parameter_value!([f32; 3], Vec3);
runtime_parameter_value!(Vec3Range, Vec3Range);
runtime_parameter_value!(CompiledVec3Curve, Vec3Curve);
runtime_parameter_value!([f32; 4], Vec4);
runtime_parameter_value!(String, Text);
runtime_parameter_value!(ScalarRange, Range);
runtime_parameter_value!(CompiledCurve, Curve);
runtime_parameter_value!(CompiledGradient, Gradient);
runtime_parameter_value!(EmitterShape, Shape);
runtime_parameter_value!(AssetId, Asset);
runtime_parameter_value!(MaterialId, Material);

#[derive(Debug, Clone, PartialEq)]
pub enum ScalarSource {
    Constant(Expression<f32>),
    RandomRange(Expression<ScalarRange>),
    Curve {
        value: Expression<CompiledCurve>,
        domain: PropertyEvaluationDomain,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum VectorSource {
    Constant(Expression<[f32; 3]>),
    RandomRange(Expression<Vec3Range>),
    Curve {
        value: Expression<CompiledVec3Curve>,
        domain: PropertyEvaluationDomain,
    },
}

/// A typed operation in a compiled emitter execution plan.
#[derive(Debug, Clone, PartialEq)]
pub enum Instruction {
    Emit {
        source: ModuleId,
        spawn_rate: ScalarSource,
        burst_count: Expression<u32>,
    },
    SampleShape {
        source: ModuleId,
        shape: Expression<EmitterShape>,
    },
    Initialize {
        source: ModuleId,
        lifetime: Expression<ScalarRange>,
        speed: Expression<ScalarRange>,
        direction: Expression<[f32; 3]>,
        spread_degrees: Expression<f32>,
        angular_velocity: Expression<ScalarRange>,
        velocity_distribution: aestra_core::VelocityDistribution,
    },
    Motion {
        source: ModuleId,
        gravity: VectorSource,
        drag: ScalarSource,
        turbulence: ScalarSource,
    },
    Appearance {
        source: ModuleId,
        size: Expression<CompiledCurve>,
        opacity: Expression<CompiledCurve>,
        color: Expression<CompiledGradient>,
    },
}

impl Instruction {
    pub fn source(&self) -> ModuleId {
        match self {
            Self::Emit { source, .. }
            | Self::SampleShape { source, .. }
            | Self::Initialize { source, .. }
            | Self::Motion { source, .. }
            | Self::Appearance { source, .. } => *source,
        }
    }
}

/// Ordered operations grouped by semantic execution stage. The interpreter's execution input; the
/// generic [`CompiledLifecycleStages`] (extensible-stages M5) carries the same instructions plus stable
/// per-stage identities and is the representation the artifact and source navigation use.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExecutionPlan {
    pub emitter_update: Vec<Instruction>,
    pub particle_spawn: Vec<Instruction>,
    pub particle_update: Vec<Instruction>,
}

/// One compiled stage (extensible-stages M5): a stable [`StageId`], its stage-type identity, and the
/// ordered instructions it runs. Initially the instructions are the same typed [`Instruction`]s the
/// legacy [`ExecutionPlan`] holds; later milestones lower stages into the generic execution IR.
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledStage {
    pub id: aestra_core::StageId,
    pub stage_type: aestra_core::StageTypeId,
    pub instructions: Vec<Instruction>,
}

/// The generic, ordered compiled stage plan of one emitter (extensible-stages M5): the representation
/// that replaces the fixed three-vector [`ExecutionPlan`] as the compiler's *only* stage model. Every
/// stage carries a stable identity, so source navigation and the artifact are stage-id based rather
/// than tied to the three hardcoded lifecycle slots.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CompiledLifecycleStages {
    pub stages: Vec<CompiledStage>,
}

impl CompiledLifecycleStages {
    /// Builds the generic stages from the legacy three-vector plan, assigning each non-empty stage a
    /// deterministic id derived from the emitter and its stage type (extensible-stages M5). Stages keep
    /// their canonical lifecycle order (emitter update, then particle spawn, then particle update).
    pub fn from_execution_plan(plan: &ExecutionPlan, emitter: EmitterId) -> Self {
        let mut stages = Vec::new();
        for (stage_type, instructions) in [
            (
                aestra_core::AESTRA_STAGE_EMITTER_UPDATE,
                &plan.emitter_update,
            ),
            (
                aestra_core::AESTRA_STAGE_PARTICLE_SPAWN,
                &plan.particle_spawn,
            ),
            (
                aestra_core::AESTRA_STAGE_PARTICLE_UPDATE,
                &plan.particle_update,
            ),
        ] {
            if instructions.is_empty() {
                continue;
            }
            stages.push(CompiledStage {
                id: aestra_core::StageId::for_name(&format!("{}:{stage_type}", emitter.as_uuid())),
                stage_type: aestra_core::StageTypeId::new(stage_type),
                instructions: instructions.clone(),
            });
        }
        Self { stages }
    }

    /// The instructions of the stage of a given stage type, or an empty slice.
    pub fn stage_instructions(&self, stage_type: &str) -> &[Instruction] {
        self.stages
            .iter()
            .find(|stage| stage.stage_type.as_str() == stage_type)
            .map_or(&[], |stage| &stage.instructions)
    }

    /// Rebuilds the legacy three-vector plan the interpreter consumes (extensible-stages M5). Bit- and
    /// order-equivalent to the plan the stages were built from, so CPU behavior is unchanged.
    pub fn to_execution_plan(&self) -> ExecutionPlan {
        ExecutionPlan {
            emitter_update: self
                .stage_instructions(aestra_core::AESTRA_STAGE_EMITTER_UPDATE)
                .to_vec(),
            particle_spawn: self
                .stage_instructions(aestra_core::AESTRA_STAGE_PARTICLE_SPAWN)
                .to_vec(),
            particle_update: self
                .stage_instructions(aestra_core::AESTRA_STAGE_PARTICLE_UPDATE)
                .to_vec(),
        }
    }

    /// The stage that runs the instruction sourced from `module`, for stage-id source navigation
    /// (extensible-stages M5).
    pub fn stage_of_module(&self, module: ModuleId) -> Option<&CompiledStage> {
        self.stages.iter().find(|stage| {
            stage
                .instructions
                .iter()
                .any(|instruction| instruction.source() == module)
        })
    }

    pub fn is_empty(&self) -> bool {
        self.stages.is_empty()
    }
}

/// A compiled *extension* renderer (extensible-stages M8): a community/plugin renderer that the core
/// backends do not know how to draw. It is carried generically — a renderer-type identity plus a
/// self-describing property payload — so extension renderers need **no** new `RendererPlanKind` variant
/// in core. `material` and asset references stay structural (§16), so a missing-plugin renderer still
/// reports and preserves its bindings. A plugin's native runtime consumes these; the built-in render
/// path ignores them.
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledExtensionRenderer {
    pub source: RendererId,
    pub renderer_type: aestra_core::RendererTypeId,
    pub material: MaterialId,
    pub payload: aestra_core::PropertyBag,
}

/// One plugin module lowered for its extension stage (extensible-stages M10): which kernel entry it
/// contributes and the resolved property values that kernel reads. Produced by the module type's
/// registered lowerer; consumed by the host stage's lowerer and, at run time, by the plugin's backend.
#[derive(Debug, Clone, PartialEq)]
pub struct ExtensionModulePlan {
    pub source: ModuleId,
    pub module_type: aestra_core::ModuleTypeId,
    /// The kernel entry point (or kernel fragment) this module contributes.
    pub entry_point: String,
    /// Inputs read from host binding fields, by input name (host bindings HB4). The payload keeps
    /// each input's authored value as the fallback.
    pub host_fields: BTreeMap<String, CompiledHostFieldRef>,
    /// The module's resolved property values: its authored payload with schema defaults filled in.
    pub parameters: aestra_core::PropertyBag,
}

/// A stateful emitter following a vector field one of the effect's domains simulates (fluid F2b).
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledFieldFollow {
    /// Index of the domain in [`CompiledEffect::extension_stages`].
    pub stage: usize,
    /// The field sampled: planar XY velocity or spatial XYZ velocity in a 3- or 4-channel field.
    pub field: FieldLayout,
    /// How fast velocity adopts the field's value, per second.
    pub strength: f32,
}

/// A stateful emitter homing on a target (host bindings HB7): how it steers, and where its target
/// comes from — a host binding's fields (world space), or a fixed point (effect space).
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledHoming {
    pub config: HomingConfig,
    /// The target without a binding, in effect space.
    pub target: [f32; 3],
    pub target_velocity: [f32; 3],
    /// The binding field supplying the target's position, when one does.
    pub target_source: Option<CompiledHostFieldRef>,
    /// The binding field supplying its velocity, when one does.
    pub velocity_source: Option<CompiledHostFieldRef>,
}

impl CompiledHoming {
    /// The target for the current tick from `instance`'s bindings: the bound position (and velocity),
    /// taken into effect space by `world_to_effect` (3×4 rows, as [`FrameConstants`]), while the
    /// binding supplies it; `None` while it does not (the target is lost); the fixed target when the
    /// input is not bound.
    pub fn resolve(
        &self,
        instance: &EffectInstance,
        world_to_effect: [[f32; 4]; 3],
    ) -> Option<HomingTarget> {
        self.resolve_with(
            instance.effect(),
            |slot| instance.binding(slot),
            world_to_effect,
        )
    }

    /// [`Self::resolve`] from any binding values — those a [`BindingTrace`] holds for a past tick
    /// (host bindings HB8), say. `binding(slot)` is the value readers see in that slot.
    pub fn resolve_with<'a>(
        &self,
        effect: &CompiledEffect,
        binding: impl Fn(BindingSlot) -> Option<&'a BindingSnapshot>,
        world_to_effect: [[f32; 4]; 3],
    ) -> Option<HomingTarget> {
        let read = |source: &CompiledHostFieldRef| {
            let snapshot = binding(source.binding)?;
            let layout = &effect.bindings[source.binding.0].layout;
            match snapshot.field(layout, &source.field)? {
                [x, y, z] => Some([*x, *y, *z]),
                _ => None,
            }
        };
        let place = |v: [f32; 3], w: f32| {
            std::array::from_fn(|row| {
                let r = world_to_effect[row];
                r[0] * v[0] + r[1] * v[1] + r[2] * v[2] + r[3] * w
            })
        };
        let position = match &self.target_source {
            Some(source) => place(read(source)?, 1.0),
            None => self.target,
        };
        let velocity = match &self.velocity_source {
            Some(source) => read(source).map_or([0.0; 3], |v| place(v, 0.0)),
            None => self.target_velocity,
        };
        Some(HomingTarget { position, velocity })
    }
}

/// An emitter attached to a host binding (host bindings HB7b): its transform follows the bound
/// object — a hand, a blade tip — while the effect itself stays put. Attached emitters are stateful,
/// so each spawn lands where the object is at that tick and the particles in flight keep their
/// motion: a moving object leaves a wake.
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledAttachment {
    /// The binding field supplying the object's position (world space).
    pub position: CompiledHostFieldRef,
    /// The binding field supplying its rotation (a unit quaternion `xyzw`, world space), when the
    /// emitter inherits it.
    pub rotation: Option<CompiledHostFieldRef>,
}

impl CompiledAttachment {
    /// The emitter's effect-space transform this frame: `authored`, relative to the bound pose taken
    /// into effect space by `world_to_effect` (3×4 rows, as [`FrameConstants`]). The translation is the
    /// bound position plus the authored offset (rotated by the bound rotation when inherited); the
    /// rotation is the bound one composed with the authored one when inherited, else the authored one;
    /// the scale is the authored one. `None` while the binding supplies no position — the caller keeps
    /// the last transform, so an emitter whose object vanishes stays where it was last seen.
    pub fn resolve(
        &self,
        instance: &EffectInstance,
        world_to_effect: [[f32; 4]; 3],
        authored: EmitterTransform,
    ) -> Option<EmitterTransform> {
        self.resolve_with(
            instance.effect(),
            |slot| instance.binding(slot),
            world_to_effect,
            authored,
        )
    }

    /// [`Self::resolve`] from any binding values — a [`BindingTrace`]'s for a past tick (host
    /// bindings HB8), say.
    pub fn resolve_with<'a>(
        &self,
        effect: &CompiledEffect,
        binding: impl Fn(BindingSlot) -> Option<&'a BindingSnapshot>,
        world_to_effect: [[f32; 4]; 3],
        authored: EmitterTransform,
    ) -> Option<EmitterTransform> {
        let read = |source: &CompiledHostFieldRef| {
            let snapshot = binding(source.binding)?;
            let layout = &effect.bindings[source.binding.0].layout;
            snapshot.field(layout, &source.field).map(<[f32]>::to_vec)
        };
        let position = match read(&self.position)?.as_slice() {
            [x, y, z] => glam::Vec3::new(*x, *y, *z),
            _ => return None,
        };
        let rows = world_to_effect;
        let linear = glam::Mat3::from_cols_array_2d(&[
            [rows[0][0], rows[0][1], rows[0][2]],
            [rows[1][0], rows[1][1], rows[1][2]],
            [rows[2][0], rows[2][1], rows[2][2]],
        ])
        .transpose();
        let offset = glam::Vec3::new(rows[0][3], rows[1][3], rows[2][3]);
        let bound = linear * position + offset;
        let authored_translation = glam::Vec3::from_array(authored.translation);
        let authored_rotation = glam::Quat::from_array(authored.rotation);
        let authored_rotation = if authored_rotation.length_squared() > 1e-12 {
            authored_rotation.normalize()
        } else {
            glam::Quat::IDENTITY
        };
        let Some(source) = &self.rotation else {
            return Some(EmitterTransform {
                translation: (bound + authored_translation).to_array(),
                ..authored
            });
        };
        let world_rotation = match read(source).as_deref() {
            Some([x, y, z, w]) => glam::Quat::from_xyzw(*x, *y, *z, *w),
            _ => glam::Quat::IDENTITY,
        };
        // The effect's rotation, without its scale: each column of `linear` normalized.
        let columns = [linear.x_axis, linear.y_axis, linear.z_axis];
        let rotation = if columns.iter().all(|column| column.length_squared() > 1e-12) {
            glam::Quat::from_mat3(&glam::Mat3::from_cols(
                columns[0].normalize(),
                columns[1].normalize(),
                columns[2].normalize(),
            ))
        } else {
            glam::Quat::IDENTITY
        };
        let bound_rotation = (rotation * world_rotation).normalize();
        if !bound_rotation.is_finite() {
            return None;
        }
        Some(EmitterTransform {
            translation: (bound + bound_rotation * authored_translation).to_array(),
            rotation: (bound_rotation * authored_rotation).to_array(),
            scale: authored.scale,
        })
    }
}

/// A stateful emitter spawning its particles where one of the effect's domains asks for them (fluid
/// F10, G8): each tick, after the domain's, one particle per record of the domain's emission list —
/// at the record's position, with the record's velocity scaled by `inherit` plus the emitter's own
/// launch velocity. Lifetimes and the rest come from the emitter's modules.
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledDomainSpawn {
    /// Index of the domain in [`CompiledEffect::extension_stages`].
    pub stage: usize,
    /// The emission list read.
    pub emission: EmissionLayout,
    /// How much of the record's velocity the particle starts with.
    pub inherit: f32,
}

/// A compiled *extension* stage (extensible-stages M10): an authored simulation stage whose registered
/// stage type comes from a plugin, lowered by that plugin into a portable [`ExecutionBlock`]. Carried
/// generically beside the lifecycle stages — like [`CompiledExtensionRenderer`], no core enum grows.
/// The built-in particle path does not execute these; a backend that supports the stage does.
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledExtensionStage {
    pub id: aestra_core::StageId,
    pub stage_type: aestra_core::StageTypeId,
    pub name: String,
    pub modules: Vec<ExtensionModulePlan>,
    pub block: ExecutionBlock,
    /// Whether the stage type declares a CPU reference evaluator (extensible plan §13.3). `false` for
    /// GPU-only plugin stages: the CPU runtime skips them and tools must say so, never pretend.
    pub cpu_reference: bool,
    /// How the backend draws the stage's fields (fluid F3). Kept apart from `block`: presentation is
    /// never state, so editing a look never restarts the simulation.
    pub presentations: Vec<StagePresentation>,
}

/// One way an extension stage presents itself (fluid F3), returned by its lowerer beside the block.
#[derive(Debug, Clone, PartialEq)]
pub enum StagePresentation {
    Volume(VolumePresentation),
}

/// Fields a volume presentation binds at most.
pub const MAX_VOLUME_FIELDS: usize = 4;
/// Constant words a volume presentation passes its program at most.
pub const MAX_VOLUME_CONSTANTS: usize = 64;

/// A volume ray-marched through a stage's grid fields (fluid F3). The backend draws the fields' box,
/// uploads each field into a 3-D texture sampled with trilinear filtering, and calls the program's
/// march function for every covered pixel, with a ray already clipped to the box and the scene. The
/// plugin owns the look (absorption, lighting, emission); core owns only the geometry.
///
/// The march function has the signature `fn(ray: AestraVolumeRay) -> vec4<f32>` and returns a
/// premultiplied colour. It samples field slot `i` with `aestra_volume_field(i, uvw)` and reads constant
/// word `i` with `aestra_volume_constant(i)` (see the backend's volume prelude).
#[derive(Debug, Clone, PartialEq)]
pub struct VolumePresentation {
    /// The registered program whose WGSL defines the march function.
    pub program: aestra_core::ComputeProgramId,
    /// The march function's name.
    pub entry_point: String,
    /// The fields bound as slots `0..`, in order: grid fields the block declares, sharing one grid.
    pub fields: Vec<aestra_core::ResourceTypeId>,
    /// Words the march function reads, in a layout private to the program.
    pub constants: Vec<u32>,
}

impl VolumePresentation {
    /// The field layouts bound, in slot order; an error names what the block does not provide.
    pub fn layouts<'a>(&self, block: &'a ExecutionBlock) -> Result<Vec<&'a FieldLayout>, String> {
        if self.fields.is_empty() || self.fields.len() > MAX_VOLUME_FIELDS {
            return Err(format!(
                "a volume binds between 1 and {MAX_VOLUME_FIELDS} fields, got {}",
                self.fields.len()
            ));
        }
        if self.constants.len() > MAX_VOLUME_CONSTANTS {
            return Err(format!(
                "a volume passes at most {MAX_VOLUME_CONSTANTS} constant words, got {}",
                self.constants.len()
            ));
        }
        let layouts = self
            .fields
            .iter()
            .map(|resource| {
                block.field(resource).ok_or_else(|| {
                    format!(
                        "volume field '{}' is not a grid field of the stage",
                        resource.as_str()
                    )
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let first = layouts[0];
        if layouts.iter().any(|layout| {
            layout.dims != first.dims
                || layout.origin != first.origin
                || layout.cell_size != first.cell_size
        }) {
            return Err("a volume's fields must share one grid".into());
        }
        Ok(layouts)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RendererPlan {
    pub source: RendererId,
    pub material: MaterialId,
    pub kind: RendererPlanKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RendererPlanKind {
    Beam {
        start: [f32; 2],
        end: [f32; 2],
        width: f32,
    },
    Trail {
        width: f32,
        sample_interval: f32,
        lifetime: f32,
        max_points: u32,
        // Zero preserves the legacy parent-sized owner pool.
        max_trails: u32,
        sampling: aestra_core::TrailSamplingMode,
        sample_distance: f32,
        curve_tolerance: f32,
        uv_mode: aestra_core::TrailUvMode,
        tile_length: f32,
        end_cap: aestra_core::TrailEndCap,
    },
    Ribbon {
        width: f32,
        strand_count: u32,
    },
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
}

#[derive(Debug, Clone, PartialEq)]
pub enum MaterialColorPlan {
    ParticleColor,
    Value(Expression<[f32; 4]>),
}

/// One compiled material shared by every renderer that references its stable ID.
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledMaterial {
    pub source: MaterialId,
    pub name: String,
    pub blend: BlendMode,
    pub softness: Expression<f32>,
    pub color: MaterialColorPlan,
    pub texture: Option<AssetId>,
    pub uv: UvRect,
}

/// One resolved entry in the compiled effect's renderer asset registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledAsset {
    pub source: AssetId,
    pub name: String,
    pub kind: AssetKind,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompiledFlipbook {
    pub source: AssetId,
    pub name: String,
    pub texture: AssetId,
    pub frames: Vec<UvRect>,
    pub frame_rate: f32,
    /// Cumulative frame end times in seconds. Empty uses the uniform frame rate.
    pub frame_ends: Vec<f32>,
    pub looping: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeStage {
    EmitterUpdate,
    ParticleSpawn,
    ParticleUpdate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IrLocation {
    pub emitter_index: usize,
    pub stage: RuntimeStage,
    pub instruction_index: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompiledEmitter {
    pub source: EmitterId,
    pub region: aestra_core::EmitterRegionId,
    pub name: String,
    pub enabled: bool,
    pub transform: EmitterTransform,
    pub start_time: f32,
    pub source_offset: f32,
    pub source_duration: f32,
    pub duration: f32,
    pub seed_index: u32,
    pub max_particles: u32,
    /// The derived execution class of this emitter-region's simulation island (hybrid roadmap M2/M3).
    /// Every current effect is `Analytic`; the compiler derives this from module requirements.
    pub simulation_class: SimulationClass,
    /// Collision primitives authored on this emitter's collision modules (hybrid roadmap M10), in
    /// module order, applied by the stateful integrator after each tick. Empty for emitters without a
    /// collision module.
    pub colliders: Vec<aestra_core::Collider>,
    /// The domain field this emitter's particles follow (fluid F2b), when a Follow Field module is
    /// enabled. Only the stateful GPU backend runs it; the CPU reference cannot (the field lives on
    /// the GPU), which the effect's requirements report as `gpu_fields`.
    pub field_follow: Option<CompiledFieldFollow>,
    /// The domain this emitter spawns from (fluid F10), when a Spawn From Domain module is enabled —
    /// in addition to its own rate. GPU-only, like `field_follow`.
    pub domain_spawn: Option<CompiledDomainSpawn>,
    /// Homing steering (host bindings HB7), when a Homing module is enabled. Run by the stateful path.
    pub homing: Option<CompiledHoming>,
    /// Opt-in shared spatial acceleration, integrated by the stateful backend.
    pub spatial_flow: Option<aestra_core::spatial_flow::SpatialFlow>,
    pub particle_sampling: Option<aestra_core::particle_sampling::ParticleSampling>,
    /// The host binding this emitter follows (host bindings HB7b), when it is attached to one.
    pub attachment: Option<CompiledAttachment>,
    /// The interpreter's execution input (typed, three lifecycle slots).
    pub execution: ExecutionPlan,
    /// The generic, stage-identified compiled stage plan (extensible-stages M5). Holds the same
    /// instructions as `execution` plus stable per-stage identities; it is what the artifact serializes
    /// and what stage-id source navigation resolves against. Derivable from `execution` and vice versa.
    pub stages: CompiledLifecycleStages,
    pub renderers: Vec<RendererPlan>,
    /// Material-free presentation plans. Never run by simulation or event delivery.
    pub scene_outputs: Vec<SceneOutputPlan>,
    /// Extension (plugin) renderers on this emitter (extensible-stages M8), carried generically so no
    /// core `RendererPlanKind` variant is needed. Empty for effects using only built-in renderers.
    pub extension_renderers: Vec<CompiledExtensionRenderer>,
    /// Extension (plugin) stages on this emitter (extensible-stages M10), each lowered by its plugin to
    /// an execution block. Empty for effects that use no plugin stages.
    pub extension_stages: Vec<CompiledExtensionStage>,
}

impl CompiledEmitter {
    /// Whether the emitter reads a domain's state — follows its field (fluid F2b) or spawns from its
    /// emission list (fluid F10) — and so must advance in lockstep with the effect's domains.
    pub fn coupled(&self) -> bool {
        self.field_follow.is_some() || self.domain_spawn.is_some()
    }

    /// The simulation-state layout this emitter-region requires between ticks, derived from its
    /// class (hybrid roadmap M4). Analytic emitters return an empty layout — no persistent buffer.
    pub fn simulation_state_layout(&self) -> SimulationStateLayout {
        SimulationStateLayout::for_class(self.simulation_class)
    }

    /// The collision input provider this emitter requires, if any (hybrid roadmap M11). Today the only
    /// source is authored colliders, so an emitter carrying colliders declares
    /// [`CollisionProvider::AUTHORED`]; engine scene-collision sources would surface here too.
    pub fn collision_provider(&self) -> Option<aestra_core::CollisionProvider> {
        self.collision_providers().into_iter().next()
    }

    /// Every collision input provider this emitter requires (hybrid roadmap M11): authored colliders,
    /// and the host's world geometry for `World` colliders (host bindings HB10) — static data within
    /// a world revision (a new world restarts the history), so time-addressable.
    pub fn collision_providers(&self) -> Vec<aestra_core::CollisionProvider> {
        use aestra_core::ColliderShape;
        let has = |test: fn(&ColliderShape) -> bool| {
            self.colliders.iter().any(|collider| test(&collider.shape))
        };
        let mut providers = Vec::new();
        if has(|shape| {
            !matches!(
                shape,
                ColliderShape::World { .. } | ColliderShape::Physics { .. }
            )
        }) {
            providers.push(aestra_core::CollisionProvider::AUTHORED);
        }
        if has(|shape| matches!(shape, ColliderShape::World { .. })) {
            providers.push(aestra_core::CollisionProvider {
                source: aestra_core::CollisionInputSource::SignedDistanceField,
                availability: aestra_core::HostInputAvailability::TimeAddressable,
            });
        }
        // The host's physics bodies move under its own simulation, which nothing records: a
        // backward seek replays past ticks against the present bodies.
        if has(|shape| matches!(shape, ColliderShape::Physics { .. })) {
            providers.push(aestra_core::CollisionProvider {
                source: aestra_core::CollisionInputSource::EnginePhysicsQuery,
                availability: aestra_core::HostInputAvailability::ForwardOnly,
            });
        }
        providers
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompiledParameter {
    pub source: ParameterId,
    pub name: String,
    pub value_type: ValueType,
    pub default: RuntimeValue,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OptimizationStats {
    /// Resolved material call-output sites, including nested sites within shared expansions.
    pub material_function_calls_authored: usize,
    /// Call-output sites removed by sharing or dead-value removal.
    pub material_function_calls_eliminated: usize,
    /// Distinct material invocation/output pairs contributing optimized values.
    pub material_function_calls_live: usize,
    pub constant_expressions: usize,
    pub runtime_parameter_reads: usize,
    pub eliminated_attributes: usize,
    /// Repeated pure semantic-material expressions represented by one IR value.
    pub material_common_subexpressions: usize,
    /// Shader-static semantic-material reads replaced before backend code generation.
    pub material_specialized_parameter_reads: usize,
    /// Semantic-material Select branches discarded from a shader-static condition.
    pub material_pruned_static_branches: usize,
    /// Dynamic inputs, parameters, samples, and calls removed from live material shaders.
    pub material_pruned_features: usize,
    /// Enabled semantic texture samples before material optimization.
    pub material_texture_samples_authored: usize,
    /// Texture samples removed by specialization, commoning, or dead-value elimination.
    pub material_texture_samples_eliminated: usize,
    /// Texture samples remaining in optimized material shaders.
    pub material_texture_samples_live: usize,
}

/// Immutable, engine-independent output of the Aestra compiler.
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledEffect {
    pub source: EffectId,
    pub name: String,
    pub duration: f32,
    pub playback_mode: EffectPlaybackMode,
    pub host_transform_track: Option<Arc<CompiledHostTransformTrack>>,
    pub seek_mode: SimulationSeekMode,
    pub assets: Vec<CompiledAsset>,
    pub flipbooks: Vec<CompiledFlipbook>,
    pub materials: Vec<CompiledMaterial>,
    /// Engine-neutral semantic programs required by this effect's material instances.
    pub material_programs: Vec<MaterialProgram>,
    /// Effect-local semantic instances referenced directly by renderer plans.
    pub material_instances: Vec<MaterialInstance>,
    pub parameters: Vec<CompiledParameter>,
    pub parameter_slots: BTreeMap<ParameterId, ParameterSlot>,
    /// Host binding slots, in declaration order (host bindings HB2).
    pub bindings: Vec<CompiledBinding>,
    pub binding_slots: BTreeMap<aestra_core::BindingId, BindingSlot>,
    /// Host-field reads by module inputs, in input-table order after the parameters (HB4).
    pub host_fields: Vec<CompiledHostField>,
    pub particle_layout: ParticleLayout,
    pub emitters: Vec<CompiledEmitter>,
    /// The effect's own simulation stages (fluid F2) — shared domains, lowered like emitter stages.
    pub extension_stages: Vec<CompiledExtensionStage>,
    pub effect_clips: Vec<CompiledEffectClip>,
    pub choreography_events: Vec<CompiledChoreographyEvent>,
    /// Particle event links (host bindings HB9b), in authored order — the order they apply each tick.
    pub event_links: Vec<CompiledEventLink>,
    /// Effect-scale event routes (event system E3), in authored order.
    pub event_routes: Vec<CompiledEventRoute>,
    pub point_lights: Vec<CompiledPointLightBinding>,
    /// Declared event inputs (event system E1), as authored: part of the public interface.
    pub event_inputs: Vec<aestra_core::EventDefinition>,
    /// Declared event outputs (event system E1), as authored.
    pub event_outputs: Vec<aestra_core::EventDefinition>,
    pub requirements: EffectRequirements,
    pub max_particles: usize,
    pub source_map: BTreeMap<ModuleId, IrLocation>,
    pub optimizations: OptimizationStats,
    /// The quality tier the effect was compiled for (fluid F12); `high` is the authored effect.
    pub tier: QualityTier,
}

/// A compiled particle event link (host bindings HB9b): after every emitter has advanced a tick, the
/// events of `trigger` that emitter `source`'s particles raised in it become particles of `target` —
/// `count` per event, in source-ordinal order (so a rerun reproduces every bit), at the event's
/// position, with `inherit` × its velocity plus `target`'s launch velocity. At most
/// [`PARTICLE_EVENT_CAPACITY`] events per source emitter and tick are kept. The GPU allocates each
/// link's emission list for the captured source capacity times `count` (up to 819,200 children),
/// so fan-out beyond 1,024 does not itself discard children. Source-buffer overflow is still
/// possible and loses deterministic event ordering for that tick.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompiledEventLink {
    /// Index of the source emitter in [`CompiledEffect::emitters`].
    pub source: usize,
    pub trigger: aestra_core::EventTrigger,
    /// Index of the target (sub-)emitter in [`CompiledEffect::emitters`].
    pub target: usize,
    pub count: u32,
    pub inherit: f32,
}

/// A compiled effect-scale event route (event system E3): the shared form the Event Map (E4) reads.
#[derive(Debug, Clone, PartialEq)]
pub enum CompiledEventRoute {
    InputSpawn(CompiledInputSpawn),
    ParticleOutput(CompiledParticleOutput),
}

/// An emitter's particle events raising a declared output (event system E3): each tick the particles
/// of emitter `source` raise `trigger` events, the output named `output` is raised as `aggregation`
/// says — see [`CompiledParticleOutput::raise`].
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledParticleOutput {
    /// The output's name, as hosts hear it.
    pub output: String,
    /// The source emitter's index in [`CompiledEffect::emitters`].
    pub source: usize,
    pub trigger: aestra_core::EventTrigger,
    pub aggregation: aestra_core::EventAggregation,
}

/// A declared input spawning a burst (event system E3): each `input` event an instance receives
/// becomes `count` particles of emitter `target` (an index in [`CompiledEffect::emitters`]) at its
/// `position` field, in effect space — at the origin without one — once the event's tick has
/// advanced and applied its event links. See [`EffectInstance::input_spawn_bursts`].
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledInputSpawn {
    /// The input's name, as hosts send it.
    pub input: String,
    pub target: usize,
    pub count: u32,
    /// The name of the input's `vec3` field the burst is centered on.
    pub position: Option<String>,
}

/// Particle events kept per source emitter and tick (host bindings HB9b).
pub const PARTICLE_EVENT_CAPACITY: u32 = 1024;

/// Conservative aggregate GPU event-list allocation budget for one compiled effect. Device- and
/// quality-tier budgets can refine this once the renderer reports its actual adapter limits.
pub const PARTICLE_EVENT_LIST_BUDGET_BYTES: u64 = 128 * 1024 * 1024;

impl CompiledEffect {
    /// Whether emitter `index` is a sub-emitter: some event link (host bindings HB9b) or input route
    /// (event system E3) targets it, so it spawns only from them.
    pub fn is_event_target(&self, index: usize) -> bool {
        self.event_links.iter().any(|link| link.target == index)
            || self.input_spawns().any(|(_, route)| route.target == index)
    }

    /// The input spawn routes (event system E3), with their index in [`Self::event_routes`].
    pub fn input_spawns(&self) -> impl Iterator<Item = (usize, &CompiledInputSpawn)> {
        self.event_routes
            .iter()
            .enumerate()
            .filter_map(|(index, route)| match route {
                CompiledEventRoute::InputSpawn(spawn) => Some((index, spawn)),
                CompiledEventRoute::ParticleOutput(_) => None,
            })
    }

    /// The particle output routes (event system E3), with their index in [`Self::event_routes`].
    pub fn particle_outputs(&self) -> impl Iterator<Item = (usize, &CompiledParticleOutput)> {
        self.event_routes
            .iter()
            .enumerate()
            .filter_map(|(index, route)| match route {
                CompiledEventRoute::ParticleOutput(output) => Some((index, output)),
                CompiledEventRoute::InputSpawn(_) => None,
            })
    }

    /// The triggers emitter `index`'s particles must report, for event links (host bindings HB9b)
    /// and particle output routes (event system E3), as a bit set of [`event_trigger_bit`]s.
    pub fn event_mask(&self, index: usize) -> u32 {
        let links = self
            .event_links
            .iter()
            .filter(|link| link.source == index)
            .map(|link| link.trigger);
        let outputs = self
            .particle_outputs()
            .filter(|(_, route)| route.source == index)
            .map(|(_, route)| route.trigger);
        links
            .chain(outputs)
            .fold(0, |mask, trigger| mask | event_trigger_bit(trigger))
    }

    /// Shared, validated distance sampling settings for this source emitter.
    pub fn distance_emission(&self, index: usize) -> Option<(f32, u32)> {
        self.event_links
            .iter()
            .filter(|link| link.source == index)
            .map(|link| link.trigger)
            .chain(
                self.particle_outputs()
                    .filter(|(_, route)| route.source == index)
                    .map(|(_, route)| route.trigger),
            )
            .find_map(aestra_core::EventTrigger::distance_settings)
    }
}

/// Bounded records of one event kind available to a link's emission list.
pub fn event_capture_capacity(source_capacity: u32, trigger: aestra_core::EventTrigger) -> u32 {
    source_capacity
        .saturating_mul(trigger.samples_per_tick())
        .min(PARTICLE_EVENT_CAPACITY)
}

/// The bit of `trigger` in an emitter's event mask: spawn 1, death 2, collision 4, distance 16.
/// Bit 8 is reserved for accepted external births delivered only to host outputs.
pub fn event_trigger_bit(trigger: aestra_core::EventTrigger) -> u32 {
    match trigger {
        aestra_core::EventTrigger::OnSpawn => 1,
        aestra_core::EventTrigger::OnDeath => 2,
        aestra_core::EventTrigger::OnCollision => 4,
        aestra_core::EventTrigger::OnDistance { .. } => 16,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompiledChoreographyEvent {
    pub source: ChoreographyEventId,
    pub name: String,
    pub time: f32,
    pub payload: ChoreographyEventPayload,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DispatchedChoreographyEvent {
    pub source: ChoreographyEventId,
    pub name: String,
    pub time: f32,
    pub payload: ChoreographyEventPayload,
}

impl From<&CompiledChoreographyEvent> for DispatchedChoreographyEvent {
    fn from(event: &CompiledChoreographyEvent) -> Self {
        Self {
            source: event.source,
            name: event.name.clone(),
            time: event.time,
            payload: event.payload.clone(),
        }
    }
}

/// Compiled timing and deterministic-instance metadata for one reusable child effect.
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledEffectClip {
    pub source_clip: EffectClipId,
    pub source: EffectAssetRef,
    pub start_time: f32,
    pub source_offset: f32,
    pub duration: f32,
    pub transform: EmitterTransform,
    pub seed: EffectClipSeed,
    pub parameter_overrides: Vec<CompiledParameterOverride>,
    /// Child bindings filled from the parent instance's slots (host bindings HB2).
    pub binding_forwards: Vec<CompiledBindingForward>,
}

/// A validated, packed value replacing one exposed parameter on a child instance.
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledParameterOverride {
    pub source: ParameterId,
    pub slot: ParameterSlot,
    pub value: RuntimeValue,
}

impl CompiledEffectClip {
    /// Active child clock and an inverse clock offset for historical parent poses.
    /// Continuous children retain unwrapped source time; scheduling uses parent phase.
    pub fn map_instance_time(
        &self,
        parent_time: f32,
        parent: &CompiledEffect,
        child: &CompiledEffect,
    ) -> Option<(f32, f32)> {
        let phase = if parent.playback_mode.is_looping() && parent.duration > 0.0 {
            parent_time.rem_euclid(parent.duration)
        } else {
            parent_time
        };
        let child_time = self.map_time(phase, child)?;
        let parent_cycle = if parent.playback_mode.is_continuous() && parent.duration > 0.0 {
            (parent_time / parent.duration).floor() * parent.duration
        } else {
            0.0
        };
        let raw = self.source_offset + (phase - self.start_time);
        let child_cycle =
            if child.playback_mode == EffectPlaybackMode::LoopRestart && child.duration > 0.0 {
                (raw / child.duration).floor() * child.duration
            } else {
                0.0
            };
        Some((
            child_time,
            parent_cycle + self.start_time - self.source_offset + child_cycle,
        ))
    }

    pub fn map_time(&self, parent_time: f32, child: &CompiledEffect) -> Option<f32> {
        let elapsed = parent_time - self.start_time;
        if elapsed < 0.0 || elapsed > self.duration {
            return None;
        }
        let local = self.source_offset + elapsed;
        Some(if child.playback_mode.is_continuous() {
            local.max(0.0)
        } else if child.playback_mode.is_looping() && child.duration > 0.0 {
            local.rem_euclid(child.duration)
        } else {
            local.clamp(0.0, child.duration.max(0.0))
        })
    }
}

/// A compiled root plus the unique effects needed to execute all of its reusable clips.
#[derive(Debug, Clone)]
pub struct CompiledEffectProject {
    pub root: Arc<CompiledEffect>,
    pub dependencies: BTreeMap<EffectId, Arc<CompiledEffect>>,
}

impl CompiledEffectProject {
    pub fn effect(&self, id: EffectId) -> Option<&Arc<CompiledEffect>> {
        if self.root.source == id {
            Some(&self.root)
        } else {
            self.dependencies.get(&id)
        }
    }

    /// Deterministically evaluates the root and every active nested clip.
    pub fn evaluate(&self, time: f32, seed: u64, output: &mut Vec<ProjectParticleSample>) {
        output.clear();
        for scheduled in self.instances(time, seed) {
            let mut parameters = default_parameter_values(&scheduled.effect);
            apply_compiled_parameter_overrides(
                &scheduled.effect,
                &scheduled.parameter_overrides,
                &mut parameters,
            );
            let mut samples = Vec::new();
            evaluate_with_parameters(
                &scheduled.effect,
                scheduled.time,
                scheduled.seed,
                &parameters,
                EmissionCutoffs::NONE,
                &mut samples,
            );
            let world_from_effect = HostTransformContext {
                motion: scheduled.effect.host_transform_track.clone(),
                inherited: scheduled.inherited,
            }
            .matrix_at(scheduled.time);
            output.extend(samples.into_iter().map(|particle| ProjectParticleSample {
                effect: scheduled.effect.source,
                instance_path: scheduled.path.clone(),
                particle,
                world_from_effect,
            }));
        }
    }
}

/// One reference-runtime sample with enough provenance to render or profile a nested instance.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectParticleSample {
    pub effect: EffectId,
    pub instance_path: Vec<EffectClipId>,
    pub particle: ParticleSample,
    /// Full presentation matrix; `particle` remains in effect-local space.
    pub world_from_effect: [f32; 16],
}

impl CompiledEffect {
    /// Every plugin extension stage the effect runs, in a stable order: its own (effect-level)
    /// stages first, then each enabled emitter's (fluid F2).
    pub fn all_extension_stages(&self) -> impl Iterator<Item = &CompiledExtensionStage> {
        self.extension_stages.iter().chain(
            self.emitters
                .iter()
                .filter(|emitter| emitter.enabled)
                .flat_map(|emitter| &emitter.extension_stages),
        )
    }

    pub fn material(&self, id: MaterialId) -> Option<&CompiledMaterial> {
        self.materials.iter().find(|material| material.source == id)
    }

    pub fn material_instance(&self, id: MaterialId) -> Option<&MaterialInstance> {
        self.material_instances
            .iter()
            .find(|instance| instance.id == id)
    }

    pub fn material_program(&self, id: aestra_core::MaterialProgramId) -> Option<&MaterialProgram> {
        self.material_programs
            .iter()
            .find(|program| program.id == id)
    }

    pub fn flipbook(&self, id: AssetId) -> Option<&CompiledFlipbook> {
        self.flipbooks.iter().find(|flipbook| flipbook.source == id)
    }

    /// The collision inputs this effect requires and their aggregate historical availability (hybrid
    /// roadmap M11), gathered from every emitter's declared collision provider. Empty for effects that
    /// do not collide.
    pub fn collision_inputs(&self) -> aestra_core::CollisionInputs {
        aestra_core::CollisionInputs::from_providers(
            self.emitters
                .iter()
                .flat_map(CompiledEmitter::collision_providers),
        )
    }

    /// Whether this effect can be seeked *backward* exactly (hybrid roadmap M11). True unless it uses a
    /// collision provider whose past inputs cannot be reconstructed (a forward-only source): the
    /// restart/replay seek is only exact when every collision input is reproducible for a past tick.
    /// Effects with no collision — every effect today except authored-collider ones, which are
    /// time-addressable — are always exactly seekable.
    pub fn supports_exact_backward_seek(&self) -> bool {
        self.collision_inputs().supports_exact_backward_seek()
    }
}

/// A renderer-neutral particle sample produced by the reference interpreter.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParticleSample {
    pub emitter_index: usize,
    pub particle_index: u32,
    pub position: [f32; 3],
    pub size: f32,
    pub rotation: f32,
    pub color: [f32; 4],
    pub normalized_age: f32,
}

pub const DEFAULT_PLAYBACK_TICK_RATE: u32 = 60;

mod presentation_cadence;
pub use presentation_cadence::PresentationCadence;

/// Exact timeline position shared by editor, viewer, and game playback.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlaybackClock {
    tick_rate: u32,
    frame: u64,
    elapsed_frame: u64,
    accumulator: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaybackCheckpoint {
    pub tick_rate: u32,
    pub frame: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClockAdvance {
    pub ticks: u64,
    pub reached_end: bool,
}

impl Default for PlaybackClock {
    fn default() -> Self {
        Self::new(DEFAULT_PLAYBACK_TICK_RATE)
    }
}

impl PlaybackClock {
    pub fn new(tick_rate: u32) -> Self {
        Self {
            tick_rate: tick_rate.max(1),
            frame: 0,
            elapsed_frame: 0,
            accumulator: 0.0,
        }
    }

    pub fn tick_rate(&self) -> u32 {
        self.tick_rate
    }

    pub fn frame(&self) -> u64 {
        self.frame
    }

    pub fn maximum_frame(&self, duration: f32) -> u64 {
        (f64::from(duration.max(0.0)) * f64::from(self.tick_rate)).ceil() as u64
    }

    pub fn time(&self, duration: f32) -> f32 {
        self.time_for_frame(self.frame, duration)
    }

    /// Unwrapped playback time. Unlike [`Self::time`], this keeps increasing across loops.
    pub fn elapsed_time(&self) -> f32 {
        (self.elapsed_frame as f64 / f64::from(self.tick_rate)) as f32
    }

    pub fn time_for_frame(&self, frame: u64, duration: f32) -> f32 {
        (frame as f64 / f64::from(self.tick_rate)).min(f64::from(duration.max(0.0))) as f32
    }

    pub fn restart(&mut self) {
        self.frame = 0;
        self.elapsed_frame = 0;
        self.accumulator = 0.0;
    }

    pub fn seek_frame(&mut self, frame: u64, duration: f32) {
        self.frame = frame.min(self.maximum_frame(duration));
        self.elapsed_frame = self.frame;
        self.accumulator = 0.0;
    }

    pub fn seek_seconds(&mut self, time: f32, duration: f32) {
        let time = time.clamp(0.0, duration.max(0.0));
        let frame = (f64::from(time) * f64::from(self.tick_rate)).round() as u64;
        self.seek_frame(frame, duration);
    }

    /// Seeks an unwrapped simulation clock while keeping the visible playhead within one cycle.
    pub fn seek_elapsed_seconds(&mut self, time: f32, duration: f32) {
        let time = time.max(0.0);
        let elapsed_frame = (f64::from(time) * f64::from(self.tick_rate)).round() as u64;
        let maximum = self.maximum_frame(duration);
        self.elapsed_frame = elapsed_frame;
        self.frame = if maximum == 0 {
            0
        } else {
            elapsed_frame % maximum
        };
        self.accumulator = 0.0;
    }

    pub fn step_forward(&mut self, duration: f32) {
        self.seek_frame(self.frame.saturating_add(1), duration);
    }

    pub fn step_back(&mut self, duration: f32) {
        self.seek_frame(self.frame.saturating_sub(1), duration);
    }

    pub fn advance(
        &mut self,
        delta_seconds: f32,
        speed: f32,
        duration: f32,
        looping: bool,
    ) -> ClockAdvance {
        let ticks = self.accumulate_ticks(delta_seconds, speed);
        self.advance_ticks(ticks, duration, looping)
    }

    /// Advance within an effect-relative loop. The end frame is exclusive.
    /// Returns true when entering, rebasing to the first cycle, or wrapping the range.
    /// The caller can reconstruct state at the new position on these discontinuities.
    pub fn advance_in_loop(
        &mut self,
        delta_seconds: f32,
        speed: f32,
        range: std::ops::Range<u64>,
    ) -> bool {
        if range.is_empty() {
            return false;
        }
        let entering = !range.contains(&self.frame);
        let rebasing = self.elapsed_frame != self.frame;
        if entering {
            self.frame = range.start;
        }
        let ticks = self.accumulate_ticks(delta_seconds, speed);
        let until_end = range.end - self.frame;
        let wrapped = ticks >= until_end;
        self.frame = if wrapped {
            range.start + (ticks - until_end) % (range.end - range.start)
        } else {
            self.frame + ticks
        };
        self.elapsed_frame = self.frame;
        entering || rebasing || wrapped
    }

    fn accumulate_ticks(&mut self, delta_seconds: f32, speed: f32) -> u64 {
        let scaled_delta = f64::from(delta_seconds.max(0.0)) * f64::from(speed.max(0.0));
        if !scaled_delta.is_finite() || scaled_delta == 0.0 {
            return 0;
        }
        let tick_duration = 1.0 / f64::from(self.tick_rate);
        self.accumulator += scaled_delta;
        let ticks = ((self.accumulator + tick_duration * 1.0e-9) / tick_duration).floor() as u64;
        if ticks != 0 {
            self.accumulator = (self.accumulator - ticks as f64 * tick_duration).max(0.0);
        }
        ticks
    }

    /// Advance an exact number of playback ticks without rounding a seconds delta.
    /// Unlike scrub stepping, this preserves the fractional accumulator and unwrapped
    /// elapsed frame. Stateful hosts can use consecutive snapshots to advance each tick.
    pub fn advance_ticks(&mut self, ticks: u64, duration: f32, looping: bool) -> ClockAdvance {
        if ticks == 0 {
            return ClockAdvance::default();
        }
        let maximum = self.maximum_frame(duration);
        if looping {
            self.elapsed_frame = self.elapsed_frame.wrapping_add(ticks);
            self.frame = if maximum == 0 {
                0
            } else {
                self.frame.wrapping_add(ticks) % maximum
            };
            ClockAdvance {
                ticks,
                reached_end: false,
            }
        } else {
            let next = self.frame.saturating_add(ticks);
            self.frame = next.min(maximum);
            self.elapsed_frame = self.frame;
            let reached_end = next >= maximum;
            if reached_end {
                self.accumulator = 0.0;
            }
            ClockAdvance { ticks, reached_end }
        }
    }

    pub fn checkpoint(&self) -> PlaybackCheckpoint {
        PlaybackCheckpoint {
            tick_rate: self.tick_rate,
            frame: self.frame,
        }
    }

    pub fn restore(&mut self, checkpoint: PlaybackCheckpoint, duration: f32) {
        self.tick_rate = checkpoint.tick_rate.max(1);
        self.seek_frame(checkpoint.frame, duration);
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ParameterError {
    #[error("compiled effect has no runtime parameter {0}")]
    Unknown(ParameterId),
    #[error("parameter {id} expected {expected:?}, got {actual:?}")]
    TypeMismatch {
        id: ParameterId,
        expected: ValueType,
        actual: ValueType,
    },
}

/// Mutable playback state for one immutable compiled effect.
#[derive(Debug, Clone)]
pub struct EffectInstance {
    effect: Arc<CompiledEffect>,
    time: f32,
    seed: u64,
    parameters: Vec<RuntimeValue>,
    overridden: BTreeSet<ParameterSlot>,
    choreography_started: bool,
    history_epoch: u32,
    history_epoch_start_time: f32,
    history_revision: u64,
    history_policy: PlaybackHistoryPolicy,
    host_transform_track: Option<Arc<CompiledHostTransformTrack>>,
    inherited_host_transform: Arc<InheritedHostTransform>,
    /// Host binding snapshots, by slot (host bindings HB3).
    binding_inputs: BindingInputs,
    /// The recorded host input driving the bindings instead of the host (host bindings HB8).
    binding_trace: Option<Arc<BindingTrace>>,
    /// Input events received from the host, in tick order (event system E2).
    input_events: Vec<HostInputEvent>,
}

impl EffectInstance {
    pub fn new(effect: Arc<CompiledEffect>) -> Self {
        let parameters = default_parameter_values(&effect);
        let host_transform_track = effect.host_transform_track.clone();
        let binding_inputs = BindingInputs::new(effect.bindings.len());
        Self {
            binding_inputs,
            binding_trace: None,
            effect,
            host_transform_track,
            inherited_host_transform: Arc::default(),
            time: 0.0,
            input_events: Vec::new(),
            seed: 0,
            parameters,
            overridden: BTreeSet::new(),
            choreography_started: false,
            history_epoch: 0,
            history_epoch_start_time: 0.0,
            history_revision: 0,
            history_policy: PlaybackHistoryPolicy::default(),
        }
    }

    pub fn with_seed(effect: Arc<CompiledEffect>, seed: u64) -> Self {
        Self {
            seed,
            ..Self::new(effect)
        }
    }

    pub fn effect(&self) -> &Arc<CompiledEffect> {
        &self.effect
    }

    pub fn history_policy(&self) -> PlaybackHistoryPolicy {
        self.history_policy
    }

    /// Select checkpoint retention without resetting time, seed, inputs, particles
    /// or trails. Backends release cached snapshots when they consume this change.
    pub fn set_history_policy(&mut self, policy: PlaybackHistoryPolicy) {
        self.history_policy = policy;
    }

    pub fn with_history_policy(mut self, policy: PlaybackHistoryPolicy) -> Self {
        self.set_history_policy(policy);
        self
    }

    pub fn time(&self) -> f32 {
        self.time
    }

    pub fn seed(&self) -> u64 {
        self.seed
    }

    pub fn set_seed(&mut self, seed: u64) {
        if self.seed != seed {
            self.invalidate_history();
        }
        self.seed = seed;
    }

    pub fn set_parameter(&mut self, id: ParameterId, value: Value) -> Result<(), ParameterError> {
        let Some(slot) = self.effect.parameter_slots.get(&id).copied() else {
            return Err(ParameterError::Unknown(id));
        };
        let expected = self.effect.parameters[slot.0].value_type;
        let actual = value.value_type();
        if actual != expected {
            return Err(ParameterError::TypeMismatch {
                id,
                expected,
                actual,
            });
        }
        let compiled = RuntimeValue::compile(&value).ok_or(ParameterError::TypeMismatch {
            id,
            expected,
            actual,
        })?;
        if self.parameters[slot.0] != compiled {
            self.invalidate_history();
        }
        self.parameters[slot.0] = compiled;
        self.overridden.insert(slot);
        Ok(())
    }

    /// Applies compiler-validated values authored on a reusable effect clip.
    pub fn apply_compiled_parameter_overrides(&mut self, overrides: &[CompiledParameterOverride]) {
        if !overrides.is_empty() {
            self.invalidate_history();
        }
        apply_compiled_parameter_overrides(&self.effect, overrides, &mut self.parameters);
        self.overridden
            .extend(overrides.iter().map(|parameter| parameter.slot));
    }

    pub fn clear_parameter(&mut self, id: ParameterId) -> Result<(), ParameterError> {
        let Some(slot) = self.effect.parameter_slots.get(&id).copied() else {
            return Err(ParameterError::Unknown(id));
        };
        if self.overridden.contains(&slot) {
            self.invalidate_history();
        }
        self.parameters[slot.0] = self.effect.parameters[slot.0].default.clone();
        self.overridden.remove(&slot);
        Ok(())
    }

    pub fn parameter(&self, id: ParameterId) -> Option<&RuntimeValue> {
        self.effect
            .parameter_slots
            .get(&id)
            .and_then(|slot| self.parameters.get(slot.0))
    }

    /// Packed values used by compiled expressions and GPU artifact generation: the parameters, then
    /// the current host-field values (host bindings HB4).
    pub fn parameter_values(&self) -> &[RuntimeValue] {
        &self.parameters
    }

    pub fn overridden_parameters(
        &self,
    ) -> impl Iterator<Item = (&CompiledParameter, &RuntimeValue)> {
        self.overridden
            .iter()
            .map(|slot| (&self.effect.parameters[slot.0], &self.parameters[slot.0]))
    }

    pub fn seek(&mut self, time: f32) {
        self.mark_history_discontinuity();
        self.set_playback_time(time);
        self.history_epoch_start_time = self.time;
    }

    /// Discontinuity token consumed by history-based presentation (for example trails).
    pub fn history_epoch(&self) -> u32 {
        self.history_epoch
    }

    /// Time of the latest seek/restart/context discontinuity. Particle-output
    /// delivery suppresses reconstruction through this boundary, then resumes
    /// for subsequent live ticks. This is not the moving playback time.
    pub fn history_epoch_start_time(&self) -> f32 {
        self.history_epoch_start_time
    }

    /// Discard observed history and any reusable checkpoints after a context edit.
    /// Use [`Self::mark_history_discontinuity`] for an external-clock seek instead.
    pub fn invalidate_history(&mut self) {
        self.history_revision = self.history_revision.wrapping_add(1);
        self.mark_history_discontinuity();
    }

    /// Simulation-context revision. Unlike the epoch, ordinary seeks do not change it.
    pub fn history_revision(&self) -> u64 {
        self.history_revision
    }

    pub fn host_transform_track(&self) -> Option<&Arc<CompiledHostTransformTrack>> {
        self.host_transform_track.as_ref()
    }

    /// Replace explicit motion atomically; equivalent tracks preserve compatible checkpoints.
    /// `None` returns to the host's ordinary live placement.
    pub fn set_host_transform_track(&mut self, track: Option<Arc<CompiledHostTransformTrack>>) {
        if self.host_transform_track != track {
            self.host_transform_track = track;
            self.invalidate_history();
        }
    }

    /// This instance's own animated pose, without inherited clip transforms.
    /// Use `host_transform_context().matrix_at(time)` for the full presentation pose.
    pub fn host_transform_at(&self, time: f32) -> EmitterTransform {
        self.host_transform_track
            .as_ref()
            .map_or_else(EmitterTransform::default, |track| track.sample(time))
    }

    /// Replace historical ancestry. Equivalent chains preserve replay checkpoints;
    /// changed tracks, placements or clock offsets invalidate them.
    pub fn set_inherited_host_transform(&mut self, inherited: Arc<InheritedHostTransform>) {
        if self.inherited_host_transform != inherited {
            self.inherited_host_transform = inherited;
            self.invalidate_history();
        }
    }

    pub fn host_transform_context(&self) -> HostTransformContext {
        HostTransformContext {
            motion: self.host_transform_track.clone(),
            inherited: self.inherited_host_transform.clone(),
        }
    }

    /// Start a new observation sequence without invalidating compatible checkpoints.
    pub fn mark_history_discontinuity(&mut self) {
        self.mark_history_discontinuity_at(self.time);
    }

    /// Begin an observation sequence at an explicit seek destination.
    pub fn mark_history_discontinuity_at(&mut self, time: f32) {
        self.history_epoch = self.history_epoch.wrapping_add(1);
        self.history_epoch_start_time = time.max(0.0);
    }

    /// Synchronize normal playback to an external clock without treating every frame as a seek.
    pub fn set_playback_time(&mut self, time: f32) {
        if time < self.time {
            self.mark_history_discontinuity_at(time);
        }
        self.time = if self.effect.playback_mode.is_continuous() {
            time.max(0.0)
        } else {
            time.clamp(0.0, self.effect.duration)
        };
        self.choreography_started = true;
        self.sync_binding_trace();
    }

    pub fn restart(&mut self) {
        self.mark_history_discontinuity();
        self.time = 0.0;
        self.history_epoch_start_time = 0.0;
        self.choreography_started = false;
        // A restart is a new spawn: `SnapshotOnSpawn` bindings latch again (host bindings HB3).
        self.relatch_spawn_bindings();
        self.sync_binding_trace();
    }

    pub fn advance(&mut self, delta_seconds: f32) {
        let next = self.time + delta_seconds;
        if delta_seconds < 0.0
            || (self.effect.playback_mode == EffectPlaybackMode::LoopRestart
                && next >= self.effect.duration)
        {
            self.mark_history_discontinuity();
        }
        self.time = match self.effect.playback_mode {
            EffectPlaybackMode::Once => next.clamp(0.0, self.effect.duration),
            EffectPlaybackMode::LoopRestart => next.rem_euclid(self.effect.duration),
            EffectPlaybackMode::LoopContinuous => next.max(0.0),
        };
        self.sync_binding_trace();
    }

    /// Advance playback using the clock as the sole time authority, without dispatching
    /// cues. Stateful hosts should supply consecutive per-tick snapshots so binding
    /// traces and restart-loop history are updated at every simulation tick.
    pub fn advance_clock(&mut self, previous: PlaybackClock, current: PlaybackClock) {
        if previous.tick_rate() != current.tick_rate()
            || current.elapsed_frame <= previous.elapsed_frame
        {
            return;
        }
        let mode = self.effect.playback_mode;
        let duration = self.effect.duration;
        let frames = current.maximum_frame(duration);
        if mode == EffectPlaybackMode::LoopRestart
            && frames > 0
            && (current.elapsed_frame / frames != previous.elapsed_frame / frames
                || previous.frame() == frames)
        {
            self.mark_history_discontinuity();
        }
        // Integrating an f32 delta and correcting it downward would look like a
        // backward seek to set_playback_time/trail history.
        self.time = if mode.is_continuous() {
            current.elapsed_time()
        } else {
            current.time(duration)
        };
        self.sync_binding_trace();
    }

    /// Advance playback using the clock as the sole time authority, emitting
    /// all crossed cues. Supply consecutive snapshots of the same forward-playing clock;
    /// repositioning/seeking must use the explicit seek APIs instead. Different tick rates
    /// or non-forward intervals are ignored. Restart loops invalidate history once per
    /// advance that crosses a loop; ordinary forward rounding never invalidates history.
    pub fn advance_clock_with_choreography_events(
        &mut self,
        previous: PlaybackClock,
        current: PlaybackClock,
        output: &mut Vec<DispatchedChoreographyEvent>,
    ) {
        output.clear();
        if previous.tick_rate() != current.tick_rate()
            || current.elapsed_frame <= previous.elapsed_frame
        {
            return;
        }
        let mode = self.effect.playback_mode;
        let duration = self.effect.duration;
        project::for_each_clock_event_window(
            mode,
            duration,
            previous,
            current,
            !self.choreography_started,
            |window, allow_looping| {
                project::for_each_cycle_window(
                    window,
                    duration,
                    allow_looping && mode.is_looping(),
                    |window| {
                        output.extend(
                            self.effect
                                .choreography_events
                                .iter()
                                .filter(|event| {
                                    let time = f64::from(event.time);
                                    (time > window.start
                                        || (window.include_start && time == window.start))
                                        && time <= window.end
                                })
                                .map(DispatchedChoreographyEvent::from),
                        );
                    },
                );
            },
        );
        self.advance_clock(previous, current);
        self.choreography_started = true;
    }

    /// Advances playback and emits every deterministic choreography event crossed by the
    /// interval. Events at time zero fire on the first advance and again after each loop wrap.
    pub fn advance_with_choreography_events(
        &mut self,
        delta_seconds: f32,
        output: &mut Vec<DispatchedChoreographyEvent>,
    ) {
        output.clear();
        if !delta_seconds.is_finite() || delta_seconds <= 0.0 || self.effect.duration <= 0.0 {
            return;
        }
        let previous = self.time;
        if self.effect.playback_mode.is_looping() {
            let duration = self.effect.duration;
            let previous_phase = previous.rem_euclid(duration);
            let total = previous_phase + delta_seconds;
            let wraps = (total / duration).floor() as u64;
            if wraps > 0 && self.effect.playback_mode == EffectPlaybackMode::LoopRestart {
                self.mark_history_discontinuity();
            }
            let next = total.rem_euclid(duration);
            if wraps == 0 {
                append_choreography_window(
                    &self.effect.choreography_events,
                    previous_phase,
                    next,
                    !self.choreography_started && previous_phase == 0.0,
                    output,
                );
            } else {
                append_choreography_window(
                    &self.effect.choreography_events,
                    previous_phase,
                    duration,
                    !self.choreography_started && previous_phase == 0.0,
                    output,
                );
                for _ in 1..wraps {
                    append_choreography_window(
                        &self.effect.choreography_events,
                        0.0,
                        duration,
                        true,
                        output,
                    );
                }
                append_choreography_window(
                    &self.effect.choreography_events,
                    0.0,
                    next,
                    true,
                    output,
                );
            }
            self.time = if self.effect.playback_mode.is_continuous() {
                previous + delta_seconds
            } else {
                next
            };
        } else {
            let next = (previous + delta_seconds).clamp(0.0, self.effect.duration);
            append_choreography_window(
                &self.effect.choreography_events,
                previous,
                next,
                !self.choreography_started && previous == 0.0,
                output,
            );
            self.time = next;
        }
        self.choreography_started = true;
        self.sync_binding_trace();
    }

    pub fn evaluate(&self, output: &mut Vec<ParticleSample>) {
        evaluate_with_parameters(
            &self.effect,
            self.time,
            self.seed,
            &self.parameters,
            self.emission_cutoffs(),
            output,
        );
    }
}

fn append_choreography_window(
    events: &[CompiledChoreographyEvent],
    start: f32,
    end: f32,
    include_start: bool,
    output: &mut Vec<DispatchedChoreographyEvent>,
) {
    output.extend(
        events
            .iter()
            .filter(|event| {
                (event.time > start || (include_start && event.time == start)) && event.time <= end
            })
            .map(DispatchedChoreographyEvent::from),
    );
}

/// Executes a compiled effect with its default parameter values.
pub fn evaluate(effect: &CompiledEffect, time: f32, seed: u64, output: &mut Vec<ParticleSample>) {
    let parameters = default_parameter_values(effect);
    evaluate_with_parameters(
        effect,
        time,
        seed,
        &parameters,
        EmissionCutoffs::NONE,
        output,
    );
}

/// The packed input table: parameter defaults, then each host field's fallback (host bindings HB4).
fn default_parameter_values(effect: &CompiledEffect) -> Vec<RuntimeValue> {
    effect
        .parameters
        .iter()
        .map(|parameter| parameter.default.clone())
        .chain(
            effect
                .host_fields
                .iter()
                .map(|field| field.fallback.clone()),
        )
        .collect()
}

fn apply_compiled_parameter_overrides(
    effect: &CompiledEffect,
    overrides: &[CompiledParameterOverride],
    parameters: &mut [RuntimeValue],
) {
    for parameter in overrides {
        debug_assert_eq!(effect.parameters[parameter.slot.0].source, parameter.source);
        parameters[parameter.slot.0] = parameter.value.clone();
    }
}

fn evaluate_with_parameters(
    effect: &CompiledEffect,
    time: f32,
    seed: u64,
    parameters: &[RuntimeValue],
    cutoffs: EmissionCutoffs,
    output: &mut Vec<ParticleSample>,
) {
    output.clear();
    // A host's `kill` (event system E2b): from its time, nothing at all.
    if time >= cutoffs.kill_time() {
        return;
    }
    let mut emitted_per_emitter = vec![0_u32; effect.emitters.len()];
    if effect.playback_mode.is_continuous() && effect.duration > 0.0 {
        let absolute_time = time.max(0.0);
        let maximum_lifetime = effect
            .emitters
            .iter()
            .filter_map(|emitter| initializer(&emitter.execution, parameters))
            .map(|initializer| {
                initializer
                    .lifetime
                    .max
                    .max(initializer.lifetime.min)
                    .max(0.0)
            })
            .fold(0.0_f32, f32::max);
        let current_cycle = (absolute_time / effect.duration).floor() as u64;
        let oldest_time = (absolute_time - effect.duration - maximum_lifetime).max(0.0);
        let oldest_cycle = (oldest_time / effect.duration).floor() as u64;
        for cycle in (oldest_cycle..=current_cycle).rev() {
            evaluate_cycle(
                effect,
                absolute_time - cycle as f32 * effect.duration,
                cycle,
                seed,
                parameters,
                cutoffs,
                &mut emitted_per_emitter,
                output,
            );
        }
    } else {
        let effect_time = match effect.playback_mode {
            EffectPlaybackMode::Once => time.clamp(0.0, effect.duration),
            EffectPlaybackMode::LoopRestart => time.rem_euclid(effect.duration),
            EffectPlaybackMode::LoopContinuous => time.max(0.0),
        };
        evaluate_cycle(
            effect,
            effect_time,
            0,
            seed,
            parameters,
            cutoffs,
            &mut emitted_per_emitter,
            output,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate_cycle(
    effect: &CompiledEffect,
    effect_time: f32,
    cycle: u64,
    seed: u64,
    parameters: &[RuntimeValue],
    cutoffs: EmissionCutoffs,
    emitted_per_emitter: &mut [u32],
    output: &mut Vec<ParticleSample>,
) {
    let cycle_seed = seed ^ cycle.wrapping_mul(0x9e37_79b9_7f4a_7c15);

    for (emitter_index, emitter) in effect.emitters.iter().enumerate() {
        if !emitter.enabled {
            continue;
        }
        let region_time = effect_time - emitter.start_time;
        if region_time < 0.0 {
            continue;
        }
        let local_time = emitter.source_offset + region_time;
        let source_end = emitter.source_offset + emitter.duration;
        let emission_time = local_time.min(source_end);

        let Some((spawn_rate, burst_count)) = emission(&emitter.execution, parameters) else {
            continue;
        };
        let Some(shape) = shape(&emitter.execution, parameters) else {
            continue;
        };
        let Some(initializer) = initializer(&emitter.execution, parameters) else {
            continue;
        };
        let motion = motion(&emitter.execution, parameters).unwrap_or(Motion {
            gravity: ResolvedVectorSource::Constant([0.0, 0.0, 0.0]),
            drag: ResolvedScalarSource::Constant(0.0),
            turbulence: ResolvedScalarSource::Constant(0.0),
        });
        let Some(appearance) = appearance(&emitter.execution, parameters) else {
            continue;
        };

        let random = hash01(emitter.seed_index, 0x5350_4157, cycle_seed);
        let emission_count = burst_count.saturating_add(
            spawn_rate
                .emitted_until(emission_time, emitter.source_duration, random)
                .floor()
                .max(0.0) as u32,
        );
        let count = emission_count.min(emitter.max_particles);
        for index in 0..count {
            if emitted_per_emitter[emitter_index] >= emitter.max_particles {
                break;
            }
            let spawn_time = if index < burst_count {
                0.0
            } else if let Some(spawn_time) = spawn_rate.spawn_time(
                (index - burst_count) as f32,
                emitter.source_duration,
                random,
            ) {
                spawn_time
            } else {
                continue;
            };
            if spawn_time < emitter.source_offset || spawn_time >= source_end {
                continue;
            }
            // A host's `stop_emitting` (event system E2b): nothing born from its time, in instance
            // time — the GPU evaluates the same expression.
            let cycle_start = cycle as f32 * effect.duration;
            let birth = cycle_start + emitter.start_time + spawn_time - emitter.source_offset;
            if birth >= cutoffs.emission_end() {
                continue;
            }
            let age = local_time - spawn_time;
            let life = initializer.lifetime.sample(hash01(index, 0, cycle_seed));
            if age < 0.0 || age >= life || life <= 0.0 {
                continue;
            }

            let normalized_age = age / life;
            let drag = motion.drag.sample(
                normalized_age,
                local_time / emitter.source_duration.max(f32::EPSILON),
                hash01(index, 12, cycle_seed),
            );
            let turbulence_strength = motion.turbulence.sample(
                normalized_age,
                local_time / emitter.source_duration.max(f32::EPSILON),
                hash01(index, 13, cycle_seed),
            );
            let gravity = motion.gravity.sample(
                normalized_age,
                local_time / emitter.source_duration.max(f32::EPSILON),
                [
                    hash01(index, 14, cycle_seed),
                    hash01(index, 15, cycle_seed),
                    hash01(index, 16, cycle_seed),
                ],
            );
            let cohort = emitter
                .particle_sampling
                .map(|s| particle_sampling::SamplingCohort::sequence(index, s.sequence_count));
            let sampling_seed = cycle_seed as u32 ^ (cycle_seed >> 32) as u32;
            let direction = if let Some(s) = emitter
                .particle_sampling
                .filter(|s| s.directions != aestra_core::particle_sampling::SamplingMode::Legacy)
            {
                particle_sampling::direction(
                    s,
                    sampling_seed,
                    cohort.unwrap(),
                    initializer.velocity_distribution,
                    initializer.direction,
                    initializer.spread_degrees,
                )
            } else if initializer.velocity_distribution.is_legacy() {
                sample_direction(
                    initializer.direction,
                    initializer.spread_degrees,
                    index,
                    cycle_seed,
                )
            } else {
                sample_velocity_distribution(
                    initializer.velocity_distribution,
                    initializer.direction,
                    initializer.spread_degrees,
                    hash01(index, 30, cycle_seed),
                    hash01(index, 31, cycle_seed),
                )
            };
            let speed = initializer.speed.sample(hash01(index, 2, cycle_seed));
            let origin = if let Some(s) = emitter
                .particle_sampling
                .filter(|s| s.positions != aestra_core::particle_sampling::SamplingMode::Legacy)
            {
                particle_sampling::position(s, sampling_seed, cohort.unwrap(), shape)
            } else {
                sample_shape(shape, index, cycle_seed)
            };
            let damping = (-drag.max(0.0) * age).exp();
            let travel = if drag.abs() < 0.0001 {
                speed * age
            } else {
                speed * (1.0 - damping) / drag.max(0.0001)
            };
            let turbulence = [
                turbulence_strength
                    * (age * 7.0 + hash01(index, 3, cycle_seed) * std::f32::consts::TAU).sin(),
                turbulence_strength
                    * (age * 6.3 + hash01(index, 8, cycle_seed) * std::f32::consts::TAU).sin(),
                turbulence_strength
                    * (age * 7.7 + hash01(index, 10, cycle_seed) * std::f32::consts::TAU).sin(),
            ];
            let local_position = [
                origin[0] + direction[0] * travel + gravity[0] * age * age * 0.5 + turbulence[0],
                origin[1] + direction[1] * travel + gravity[1] * age * age * 0.5 + turbulence[1],
                origin[2] + direction[2] * travel + gravity[2] * age * age * 0.5 + turbulence[2],
            ];
            let position = transform_emitter_position(emitter.transform, local_position);
            let mut color = appearance.color.sample(normalized_age);
            color[3] *= appearance.opacity.sample(normalized_age);
            output.push(ParticleSample {
                emitter_index,
                particle_index: index
                    .wrapping_add((cycle as u32).wrapping_mul(emitter.max_particles.max(1))),
                position,
                size: appearance.size.sample(normalized_age)
                    * emitter.transform.scale.into_iter().fold(0.0_f32, f32::max),
                rotation: initializer
                    .angular_velocity
                    .sample(hash01(index, 4, cycle_seed))
                    * age,
                color,
                normalized_age,
            });
            emitted_per_emitter[emitter_index] += 1;
        }
    }
}

fn transform_emitter_position(transform: EmitterTransform, position: [f32; 3]) -> [f32; 3] {
    let scaled = [
        position[0] * transform.scale[0],
        position[1] * transform.scale[1],
        position[2] * transform.scale[2],
    ];
    let [qx, qy, qz, qw] = transform.rotation;
    let length = (qx * qx + qy * qy + qz * qz + qw * qw).sqrt();
    let (qx, qy, qz, qw) = (qx / length, qy / length, qz / length, qw / length);
    let tx = 2.0 * (qy * scaled[2] - qz * scaled[1]);
    let ty = 2.0 * (qz * scaled[0] - qx * scaled[2]);
    let tz = 2.0 * (qx * scaled[1] - qy * scaled[0]);
    [
        scaled[0] + qw * tx + (qy * tz - qz * ty) + transform.translation[0],
        scaled[1] + qw * ty + (qz * tx - qx * tz) + transform.translation[1],
        scaled[2] + qw * tz + (qx * ty - qy * tx) + transform.translation[2],
    ]
}

/// Selects a frame deterministically for every presentation backend.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FlipbookFrameContext {
    pub time_source: FlipbookTimeSource,
    pub playback: FlipbookPlaybackMode,
    pub random_start: bool,
    pub effect_time: f32,
    pub normalized_age: f32,
    pub particle_index: u32,
    pub seed: u64,
}

pub fn flipbook_frame_index(flipbook: &CompiledFlipbook, context: FlipbookFrameContext) -> usize {
    let count = flipbook.frames.len();
    if count <= 1 {
        return 0;
    }
    if !flipbook.frame_ends.is_empty() {
        return timed_flipbook_frame_index(flipbook, context);
    }
    let seconds = match context.time_source {
        FlipbookTimeSource::ParticleAge => {
            context.normalized_age.clamp(0.0, 1.0) * count as f32 / flipbook.frame_rate
        }
        FlipbookTimeSource::EffectTime => context.effect_time.max(0.0),
    };
    let frame_time = seconds * flipbook.frame_rate;
    let frame_floor = frame_time.floor();
    let mut frame =
        if context.time_source == FlipbookTimeSource::EffectTime && frame_time > frame_floor {
            // A published f32 boundary can round down by one representable value
            // when converted back into frame units. Match the native shader.
            frame_time.next_up() as usize
        } else {
            frame_floor as usize
        };
    if context.random_start {
        frame = frame.wrapping_add(
            (hash01(context.particle_index, 9, context.seed) * count as f32) as usize,
        );
    }
    let forward = if flipbook.looping {
        frame % count
    } else {
        frame.min(count - 1)
    };
    match context.playback {
        FlipbookPlaybackMode::Forward => forward,
        FlipbookPlaybackMode::Reverse => count - 1 - forward,
        FlipbookPlaybackMode::PingPong => {
            let period = (count - 1) * 2;
            let value = if flipbook.looping {
                frame % period
            } else {
                frame.min(period)
            };
            if value < count { value } else { period - value }
        }
    }
}

fn timed_flipbook_frame_index(flipbook: &CompiledFlipbook, context: FlipbookFrameContext) -> usize {
    let ends = &flipbook.frame_ends;
    let count = ends.len();
    let total = ends[count - 1];
    let pingpong = context.playback == FlipbookPlaybackMode::PingPong;
    let steps = if pingpong { 2 * (count - 1) } else { count };
    let step_end = |step| match context.playback {
        FlipbookPlaybackMode::Forward => ends[step],
        FlipbookPlaybackMode::Reverse if step + 1 < count => total - ends[count - 2 - step],
        FlipbookPlaybackMode::Reverse => total,
        FlipbookPlaybackMode::PingPong if step < count => ends[step],
        FlipbookPlaybackMode::PingPong => total + (ends[count - 2] - ends[steps - step - 1]),
    };
    let cycle = step_end(steps - 1);
    let mut time = match context.time_source {
        FlipbookTimeSource::ParticleAge => context.normalized_age.clamp(0.0, 1.0) * total,
        FlipbookTimeSource::EffectTime => context.effect_time.max(0.0),
    };
    if context.random_start {
        let offset = ((hash01(context.particle_index, 9, context.seed) * count as f32) as usize)
            .min(count - 1);
        if offset > 0 {
            time += step_end(offset - 1);
        }
    }
    if flipbook.looping {
        time %= cycle;
    } else if time >= cycle {
        return if context.playback == FlipbookPlaybackMode::Forward {
            count - 1
        } else {
            0
        };
    }
    // Search ordered playback boundaries, including the return leg of a ping-pong.
    let mut low = 0;
    let mut high = steps - 1;
    while low < high {
        let middle = low + (high - low) / 2;
        if time < step_end(middle) {
            high = middle;
        } else {
            low = middle + 1;
        }
    }
    match context.playback {
        FlipbookPlaybackMode::Forward => low,
        FlipbookPlaybackMode::Reverse => count - 1 - low,
        FlipbookPlaybackMode::PingPong => low.min(steps - low),
    }
}

#[derive(Clone, Copy)]
enum ResolvedScalarSource<'a> {
    Constant(f32),
    RandomRange(ScalarRange),
    Curve(&'a CompiledCurve, PropertyEvaluationDomain),
}

#[derive(Clone, Copy)]
enum ResolvedVectorSource<'a> {
    Constant([f32; 3]),
    RandomRange(Vec3Range),
    Curve(&'a CompiledVec3Curve, PropertyEvaluationDomain),
}

fn resolve_vector_source<'a>(
    source: &'a VectorSource,
    parameters: &'a [RuntimeValue],
) -> ResolvedVectorSource<'a> {
    match source {
        VectorSource::Constant(value) => ResolvedVectorSource::Constant(*value.resolve(parameters)),
        VectorSource::RandomRange(value) => {
            ResolvedVectorSource::RandomRange(*value.resolve(parameters))
        }
        VectorSource::Curve { value, domain } => {
            ResolvedVectorSource::Curve(value.resolve(parameters), *domain)
        }
    }
}

impl ResolvedVectorSource<'_> {
    fn sample(
        self,
        normalized_particle_life: f32,
        normalized_emitter_time: f32,
        random: [f32; 3],
    ) -> [f32; 3] {
        match self {
            Self::Constant(value) => value,
            Self::RandomRange(range) => range.sample(random),
            Self::Curve(curve, PropertyEvaluationDomain::ParticleLife) => {
                curve.sample(normalized_particle_life)
            }
            Self::Curve(curve, PropertyEvaluationDomain::EmitterTime) => {
                curve.sample(normalized_emitter_time)
            }
        }
    }
}

fn resolve_scalar_source<'a>(
    source: &'a ScalarSource,
    parameters: &'a [RuntimeValue],
) -> ResolvedScalarSource<'a> {
    match source {
        ScalarSource::Constant(value) => ResolvedScalarSource::Constant(*value.resolve(parameters)),
        ScalarSource::RandomRange(value) => {
            ResolvedScalarSource::RandomRange(*value.resolve(parameters))
        }
        ScalarSource::Curve { value, domain } => {
            ResolvedScalarSource::Curve(value.resolve(parameters), *domain)
        }
    }
}

impl ResolvedScalarSource<'_> {
    fn sample(
        self,
        normalized_particle_life: f32,
        normalized_emitter_time: f32,
        random: f32,
    ) -> f32 {
        match self {
            Self::Constant(value) => value,
            Self::RandomRange(range) => range.sample(random),
            Self::Curve(curve, PropertyEvaluationDomain::ParticleLife) => {
                curve.sample(normalized_particle_life)
            }
            Self::Curve(curve, PropertyEvaluationDomain::EmitterTime) => {
                curve.sample(normalized_emitter_time)
            }
        }
    }

    fn emitted_until(self, time: f32, duration: f32, random: f32) -> f32 {
        match self {
            Self::Constant(value) => time * value.max(0.0),
            Self::RandomRange(range) => time * range.sample(random).max(0.0),
            Self::Curve(curve, PropertyEvaluationDomain::EmitterTime) => {
                duration * curve.integral(time / duration.max(f32::EPSILON)).max(0.0)
            }
            Self::Curve(curve, PropertyEvaluationDomain::ParticleLife) => {
                time * curve.sample(time / duration.max(f32::EPSILON)).max(0.0)
            }
        }
    }

    fn spawn_time(self, target: f32, duration: f32, random: f32) -> Option<f32> {
        if target <= 0.0 {
            return Some(0.0);
        }
        match self {
            Self::Constant(value) => (value > 0.0).then_some(target / value),
            Self::RandomRange(range) => {
                let value = range.sample(random);
                (value > 0.0).then_some(target / value)
            }
            Self::Curve(_, _) => {
                if self.emitted_until(duration, duration, random) < target {
                    return None;
                }
                let mut low = 0.0;
                let mut high = duration;
                for _ in 0..20 {
                    let middle = (low + high) * 0.5;
                    if self.emitted_until(middle, duration, random) < target {
                        low = middle;
                    } else {
                        high = middle;
                    }
                }
                Some((low + high) * 0.5)
            }
        }
    }
}

fn emission<'a>(
    plan: &'a ExecutionPlan,
    parameters: &'a [RuntimeValue],
) -> Option<(ResolvedScalarSource<'a>, u32)> {
    plan.emitter_update
        .iter()
        .find_map(|instruction| match instruction {
            Instruction::Emit {
                spawn_rate,
                burst_count,
                ..
            } => {
                let spawn_rate = resolve_scalar_source(spawn_rate, parameters);
                Some((spawn_rate, *burst_count.resolve(parameters)))
            }
            _ => None,
        })
}

fn shape(plan: &ExecutionPlan, parameters: &[RuntimeValue]) -> Option<EmitterShape> {
    plan.particle_spawn
        .iter()
        .find_map(|instruction| match instruction {
            Instruction::SampleShape { shape, .. } => Some(*shape.resolve(parameters)),
            _ => None,
        })
}

struct Initializer {
    lifetime: ScalarRange,
    speed: ScalarRange,
    direction: [f32; 3],
    spread_degrees: f32,
    angular_velocity: ScalarRange,
    velocity_distribution: aestra_core::VelocityDistribution,
}

fn initializer(plan: &ExecutionPlan, parameters: &[RuntimeValue]) -> Option<Initializer> {
    plan.particle_spawn
        .iter()
        .find_map(|instruction| match instruction {
            Instruction::Initialize {
                lifetime,
                speed,
                direction,
                spread_degrees,
                angular_velocity,
                velocity_distribution,
                ..
            } => Some(Initializer {
                lifetime: *lifetime.resolve(parameters),
                speed: *speed.resolve(parameters),
                direction: *direction.resolve(parameters),
                spread_degrees: *spread_degrees.resolve(parameters),
                angular_velocity: *angular_velocity.resolve(parameters),
                velocity_distribution: *velocity_distribution,
            }),
            _ => None,
        })
}

struct Motion<'a> {
    gravity: ResolvedVectorSource<'a>,
    drag: ResolvedScalarSource<'a>,
    turbulence: ResolvedScalarSource<'a>,
}

fn motion<'a>(plan: &'a ExecutionPlan, parameters: &'a [RuntimeValue]) -> Option<Motion<'a>> {
    plan.particle_update
        .iter()
        .find_map(|instruction| match instruction {
            Instruction::Motion {
                gravity,
                drag,
                turbulence,
                ..
            } => Some(Motion {
                gravity: resolve_vector_source(gravity, parameters),
                drag: resolve_scalar_source(drag, parameters),
                turbulence: resolve_scalar_source(turbulence, parameters),
            }),
            _ => None,
        })
}

struct Appearance<'a> {
    size: &'a CompiledCurve,
    opacity: &'a CompiledCurve,
    color: &'a CompiledGradient,
}

fn appearance<'a>(
    plan: &'a ExecutionPlan,
    parameters: &'a [RuntimeValue],
) -> Option<Appearance<'a>> {
    plan.particle_update
        .iter()
        .find_map(|instruction| match instruction {
            Instruction::Appearance {
                size,
                opacity,
                color,
                ..
            } => Some(Appearance {
                size: size.resolve(parameters),
                opacity: opacity.resolve(parameters),
                color: color.resolve(parameters),
            }),
            _ => None,
        })
}

fn sample_shape(shape: EmitterShape, index: u32, seed: u64) -> [f32; 3] {
    let angle = hash01(index, 5, seed) * std::f32::consts::TAU;
    match shape {
        EmitterShape::Point => [0.0; 3],
        EmitterShape::Circle { radius } => {
            let radius = radius * hash01(index, 6, seed).sqrt();
            [angle.cos() * radius, angle.sin() * radius, 0.0]
        }
        EmitterShape::Ring { radius } => [angle.cos() * radius, angle.sin() * radius, 0.0],
        EmitterShape::Sphere { radius } => {
            let direction = sample_unit_sphere(index, seed, 6, 5);
            scale3(direction, radius * hash01(index, 8, seed).cbrt())
        }
        EmitterShape::Hemisphere { radius } => {
            let phi = std::f32::consts::TAU * hash01(index, 5, seed);
            let y = hash01(index, 6, seed);
            let radial = (1.0 - y * y).sqrt();
            scale3(
                [phi.cos() * radial, y, phi.sin() * radial],
                radius * hash01(index, 8, seed).cbrt(),
            )
        }
        EmitterShape::Box { half_extents } => [
            (hash01(index, 5, seed) * 2.0 - 1.0) * half_extents[0],
            (hash01(index, 6, seed) * 2.0 - 1.0) * half_extents[1],
            (hash01(index, 7, seed) * 2.0 - 1.0) * half_extents[2],
        ],
        EmitterShape::Cylinder { radius, depth } => {
            let sampled_radius = radius * hash01(index, 6, seed).sqrt();
            [
                angle.cos() * sampled_radius,
                (hash01(index, 7, seed) - 0.5) * depth,
                angle.sin() * sampled_radius,
            ]
        }
        EmitterShape::Cone { radius, depth } => {
            let y = hash01(index, 6, seed) * depth;
            let sampled_radius = radius * (y / depth.max(0.001)) * hash01(index, 7, seed).sqrt();
            [
                angle.cos() * sampled_radius,
                y,
                angle.sin() * sampled_radius,
            ]
        }
    }
}

fn sample_direction(direction: [f32; 3], spread_degrees: f32, index: u32, seed: u64) -> [f32; 3] {
    let forward = normalize3(direction);
    let half_angle = (spread_degrees.abs() * 0.5)
        .to_radians()
        .min(std::f32::consts::PI);
    if half_angle <= f32::EPSILON {
        return forward;
    }
    let cos_theta = 1.0 - hash01(index, 1, seed) * (1.0 - half_angle.cos());
    let sin_theta = (1.0 - cos_theta * cos_theta).sqrt();
    let phi = hash01(index, 11, seed) * std::f32::consts::TAU;
    let helper = if forward[1].abs() < 0.999 {
        [0.0, 1.0, 0.0]
    } else {
        [1.0, 0.0, 0.0]
    };
    let tangent = normalize3(cross3(helper, forward));
    let bitangent = cross3(forward, tangent);
    add3(
        scale3(forward, cos_theta),
        add3(
            scale3(tangent, sin_theta * phi.cos()),
            scale3(bitangent, sin_theta * phi.sin()),
        ),
    )
}

fn sample_unit_sphere(index: u32, seed: u64, z_channel: u32, angle_channel: u32) -> [f32; 3] {
    let y = hash01(index, z_channel, seed) * 2.0 - 1.0;
    let angle = hash01(index, angle_channel, seed) * std::f32::consts::TAU;
    let radial = (1.0 - y * y).sqrt();
    [angle.cos() * radial, y, angle.sin() * radial]
}

fn normalize3(value: [f32; 3]) -> [f32; 3] {
    let length = (value[0] * value[0] + value[1] * value[1] + value[2] * value[2]).sqrt();
    if length <= f32::EPSILON {
        [0.0, 1.0, 0.0]
    } else {
        scale3(value, 1.0 / length)
    }
}

fn cross3(left: [f32; 3], right: [f32; 3]) -> [f32; 3] {
    [
        left[1] * right[2] - left[2] * right[1],
        left[2] * right[0] - left[0] * right[2],
        left[0] * right[1] - left[1] * right[0],
    ]
}

fn add3(left: [f32; 3], right: [f32; 3]) -> [f32; 3] {
    [left[0] + right[0], left[1] + right[1], left[2] + right[2]]
}

fn scale3(value: [f32; 3], scale: f32) -> [f32; 3] {
    [value[0] * scale, value[1] * scale, value[2] * scale]
}

fn hash01(index: u32, channel: u32, seed: u64) -> f32 {
    let seed = (seed as u32) ^ ((seed >> 32) as u32);
    let mut value = index.wrapping_mul(0x9E37_79B9) ^ channel.wrapping_mul(0x85EB_CA6B) ^ seed;
    value ^= value >> 16;
    value = value.wrapping_mul(0x7FEB_352D);
    value ^= value >> 15;
    value = value.wrapping_mul(0x846C_A68B);
    value ^= value >> 16;
    (value as f64 / u32::MAX as f64) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volumetric_shapes_sample_all_three_axes() {
        let sphere = (0..32)
            .map(|index| sample_shape(EmitterShape::Sphere { radius: 4.0 }, index, 42))
            .collect::<Vec<_>>();
        assert!(sphere.iter().any(|position| position[2].abs() > 0.01));
        assert!(sphere.iter().all(|position| {
            position[0] * position[0] + position[1] * position[1] + position[2] * position[2]
                <= 16.0001
        }));

        let box_sample = sample_shape(
            EmitterShape::Box {
                half_extents: [2.0, 3.0, 4.0],
            },
            7,
            42,
        );
        assert!(box_sample[0].abs() <= 2.0);
        assert!(box_sample[1].abs() <= 3.0);
        assert!(box_sample[2].abs() <= 4.0);
    }

    #[test]
    fn emitter_transform_scales_rotates_and_translates_particle_positions() {
        let transform = EmitterTransform {
            translation: [3.0, 4.0, 5.0],
            rotation: [
                0.0,
                0.0,
                std::f32::consts::FRAC_1_SQRT_2,
                std::f32::consts::FRAC_1_SQRT_2,
            ],
            scale: [2.0, 1.0, 1.0],
        };
        let transformed = transform_emitter_position(transform, [1.0, 0.0, 0.0]);
        assert!((transformed[0] - 3.0).abs() < 0.0001);
        assert!((transformed[1] - 6.0).abs() < 0.0001);
        assert!((transformed[2] - 5.0).abs() < 0.0001);
    }

    #[test]
    fn launch_direction_uses_a_three_dimensional_solid_angle() {
        assert_eq!(
            sample_direction([0.0, 2.0, 0.0], 0.0, 0, 42),
            [0.0, 1.0, 0.0]
        );
        let directions = (0..32)
            .map(|index| sample_direction([0.0, 1.0, 0.0], 180.0, index, 42))
            .collect::<Vec<_>>();
        assert!(directions.iter().any(|direction| direction[2].abs() > 0.01));
        assert!(directions.iter().all(|direction| {
            let length = (direction[0] * direction[0]
                + direction[1] * direction[1]
                + direction[2] * direction[2])
                .sqrt();
            (length - 1.0).abs() < 0.0001
        }));
    }

    #[test]
    fn fixed_clock_is_independent_of_render_delta_partitioning() {
        let mut fine = PlaybackClock::default();
        let mut coarse = PlaybackClock::default();
        for _ in 0..120 {
            fine.advance(1.0 / 120.0, 1.0, 4.0, false);
        }
        for _ in 0..10 {
            coarse.advance(0.1, 1.0, 4.0, false);
        }
        assert_eq!(fine.frame(), 60);
        assert_eq!(fine.frame(), coarse.frame());
        assert_eq!(fine.time(4.0), 1.0);
    }

    #[test]
    fn clock_steps_seeks_and_restores_exact_frames() {
        let mut clock = PlaybackClock::default();
        clock.seek_seconds(0.126, 2.0);
        assert_eq!(clock.frame(), 8);
        assert_eq!(clock.time(2.0), 8.0 / 60.0);
        let checkpoint = clock.checkpoint();
        clock.step_forward(2.0);
        clock.step_back(2.0);
        assert_eq!(clock.frame(), checkpoint.frame);
        clock.restart();
        clock.restore(checkpoint, 2.0);
        assert_eq!(clock.frame(), 8);
    }

    #[test]
    fn non_looping_clock_stops_while_looping_clock_wraps() {
        let mut stopped = PlaybackClock::default();
        let result = stopped.advance(2.0, 1.0, 1.0, false);
        assert_eq!(stopped.frame(), 60);
        assert!(result.reached_end);

        let mut looping = PlaybackClock::default();
        let result = looping.advance(1.25, 1.0, 1.0, true);
        assert_eq!(looping.frame(), 15);
        assert_eq!(looping.elapsed_time(), 1.25);
        assert!(!result.reached_end);
    }

    #[test]
    fn preview_loop_range_preserves_tick_remainder_and_rebases_elapsed_time() {
        let mut clock = PlaybackClock::new(8);
        clock.seek_frame(9, 2.0);
        assert!(clock.advance_in_loop(0.1875, 1.0, 6..10));
        assert_eq!(clock.frame(), 6);
        assert!(!clock.advance_in_loop(0.0625, 1.0, 6..10));
        assert_eq!(clock.frame(), 7);
        assert!(clock.advance_in_loop(1.125, 1.0, 6..10));
        assert_eq!(clock.frame(), 8);

        clock.seek_elapsed_seconds(1.375, 1.0);
        assert_eq!(clock.frame(), 3);
        assert!(clock.advance_in_loop(0.0, 1.0, 3..5));
        assert_eq!(clock.elapsed_time(), 0.375);
        assert!(clock.advance_in_loop(0.0, 1.0, 6..10));
        assert_eq!(clock.frame(), 6);
    }

    #[test]
    fn exact_playback_ticks_preserve_fractional_time_and_loop_elapsed_frames() {
        let mut clock = PlaybackClock::default();
        clock.advance(1.0 / 120.0, 1.0, 0.31, true);
        assert_eq!(clock.frame(), 0);
        assert_eq!(clock.advance_ticks(0, 0.31, true), ClockAdvance::default());
        clock.advance_ticks(38, 0.31, true);
        assert_eq!(clock.frame(), 0);
        assert_eq!(clock.elapsed_time(), 38.0 / 60.0);
        clock.advance(1.0 / 120.0, 1.0, 0.31, true);
        assert_eq!(clock.frame(), 1);
        assert_eq!(clock.elapsed_time(), 39.0 / 60.0);
        clock.restart();
        assert!(clock.advance_ticks(2000, 18.0, false).reached_end);
        assert_eq!(clock.frame(), 1080);
        assert_eq!(clock.time(18.0), 18.0);
    }

    #[test]
    fn flipbook_frame_selection_supports_modes_and_is_deterministic() {
        let flipbook = CompiledFlipbook {
            source: AssetId::new(),
            name: "Test".into(),
            texture: AssetId::new(),
            frames: vec![UvRect::FULL; 4],
            frame_rate: 4.0,
            frame_ends: vec![],
            looping: true,
        };
        let frame = |playback, random_start| {
            flipbook_frame_index(
                &flipbook,
                FlipbookFrameContext {
                    time_source: FlipbookTimeSource::EffectTime,
                    playback,
                    random_start,
                    effect_time: 0.5,
                    normalized_age: 0.0,
                    particle_index: 7,
                    seed: 42,
                },
            )
        };
        assert_eq!(frame(FlipbookPlaybackMode::Forward, false), 2);
        assert_eq!(frame(FlipbookPlaybackMode::Reverse, false), 1);
        assert_eq!(frame(FlipbookPlaybackMode::PingPong, false), 2);
        assert_eq!(
            frame(FlipbookPlaybackMode::Forward, true),
            frame(FlipbookPlaybackMode::Forward, true)
        );
    }

    #[test]
    fn flipbook_effect_time_selects_the_expected_frame_across_playback_modes() {
        let flipbook = CompiledFlipbook {
            source: AssetId::new(),
            name: "Playback contract".into(),
            texture: AssetId::new(),
            frames: vec![UvRect::FULL; 4],
            frame_rate: 4.0,
            frame_ends: vec![],
            looping: true,
        };
        let times = [0.0, 0.25, 0.5, 0.75, 1.0];
        let cases = [
            (FlipbookPlaybackMode::Forward, [0, 1, 2, 3, 0]),
            (FlipbookPlaybackMode::Reverse, [3, 2, 1, 0, 3]),
            (FlipbookPlaybackMode::PingPong, [0, 1, 2, 3, 2]),
        ];

        for (playback, expected) in cases {
            let actual = times.map(|effect_time| {
                flipbook_frame_index(
                    &flipbook,
                    FlipbookFrameContext {
                        time_source: FlipbookTimeSource::EffectTime,
                        playback,
                        random_start: false,
                        effect_time,
                        normalized_age: 0.0,
                        particle_index: 0,
                        seed: 0,
                    },
                )
            });
            assert_eq!(actual, expected, "unexpected {playback:?} frame sequence");
        }

        let high_rate = CompiledFlipbook {
            frame_rate: 60.0,
            frames: vec![UvRect::FULL; 64],
            ..flipbook
        };
        let boundary = PlaybackClock::default().time_for_frame(63, 2.0);
        let context = FlipbookFrameContext {
            time_source: FlipbookTimeSource::EffectTime,
            playback: FlipbookPlaybackMode::Forward,
            random_start: false,
            effect_time: boundary,
            normalized_age: 0.0,
            particle_index: 0,
            seed: 0,
        };
        assert_eq!(flipbook_frame_index(&high_rate, context), 63);
        assert_eq!(
            flipbook_frame_index(
                &high_rate,
                FlipbookFrameContext {
                    effect_time: PlaybackClock::default().time_for_frame(62, 2.0),
                    ..context
                }
            ),
            62
        );
    }

    #[test]
    fn authored_flipbook_holds_follow_the_frame_through_each_playback_direction() {
        let mut flipbook = CompiledFlipbook {
            source: AssetId::new(),
            name: "Uneven holds".into(),
            texture: AssetId::new(),
            frames: vec![UvRect::FULL; 3],
            frame_rate: 1.0,
            frame_ends: vec![0.25, 0.375, 0.875],
            looping: true,
        };
        use FlipbookPlaybackMode::{Forward, PingPong, Reverse};
        let context = FlipbookFrameContext {
            time_source: FlipbookTimeSource::EffectTime,
            playback: Forward,
            random_start: false,
            effect_time: 0.0,
            normalized_age: 0.0,
            particle_index: 7,
            seed: 42,
        };
        for (playback, transitions) in [
            (Forward, [(0.25, 0, 1), (0.375, 1, 2), (0.875, 2, 0)]),
            (Reverse, [(0.5, 2, 1), (0.625, 1, 0), (0.875, 0, 2)]),
            (PingPong, [(0.375, 1, 2), (0.875, 2, 1), (1.0, 1, 0)]),
        ] {
            for (boundary, before, after) in transitions {
                for (effect_time, expected) in
                    [(f32::next_down(boundary), before), (boundary, after)]
                {
                    assert_eq!(
                        flipbook_frame_index(
                            &flipbook,
                            FlipbookFrameContext {
                                playback,
                                effect_time,
                                ..context
                            }
                        ),
                        expected
                    );
                }
            }
        }
        assert_eq!(
            flipbook_frame_index(
                &flipbook,
                FlipbookFrameContext {
                    time_source: FlipbookTimeSource::ParticleAge,
                    normalized_age: 0.5,
                    ..context
                }
            ),
            2
        );
        let expected = (hash01(context.particle_index, 9, context.seed) * 3.0) as usize;
        assert_eq!(
            flipbook_frame_index(
                &flipbook,
                FlipbookFrameContext {
                    random_start: true,
                    ..context
                }
            ),
            expected
        );
        flipbook.looping = false;
        for (playback, expected) in [(Forward, 2), (Reverse, 0), (PingPong, 0)] {
            assert_eq!(
                flipbook_frame_index(
                    &flipbook,
                    FlipbookFrameContext {
                        playback,
                        effect_time: 1.5,
                        ..context
                    }
                ),
                expected
            );
        }
    }

    #[test]
    fn emitter_time_curve_integrates_emission_and_inverts_spawn_times() {
        let curve = CompiledCurve::compile(&Curve::new(vec![
            CurveKey::new(0.0, 0.0),
            CurveKey::new(1.0, 20.0),
        ]));
        let source = ResolvedScalarSource::Curve(&curve, PropertyEvaluationDomain::EmitterTime);

        assert!((source.emitted_until(1.0, 2.0, 0.0) - 3.75).abs() < 0.0001);
        assert!((source.emitted_until(2.0, 2.0, 0.0) - 20.0).abs() < 0.0001);
        assert_eq!(source.spawn_time(0.0, 2.0, 0.0), Some(0.0));
        let tenth_spawn = source.spawn_time(10.0, 2.0, 0.0).unwrap();
        assert!((source.emitted_until(tenth_spawn, 2.0, 0.0) - 10.0).abs() < 0.001);
    }

    #[test]
    fn compiled_curves_lower_normalized_shapes_into_output_units() {
        let curve = CompiledCurve::compile(&Curve::normalized(
            vec![
                CurveKey::new(0.0, 0.0),
                CurveKey::new(0.5, 1.0),
                CurveKey::new(1.0, 0.0),
            ],
            ScalarRange::new(8.0, 24.0),
        ));

        assert_eq!(curve.sample(0.0), 8.0);
        assert_eq!(curve.sample(0.5), 24.0);
        assert_eq!(curve.sample(1.0), 8.0);
    }

    #[test]
    fn random_range_scalar_source_is_seed_sampled_but_time_stable() {
        let source = ResolvedScalarSource::RandomRange(ScalarRange::new(10.0, 30.0));
        let random = hash01(3, 0x5350_4157, 42);
        let first_second = source.emitted_until(1.0, 4.0, random);
        let second_second = source.emitted_until(2.0, 4.0, random);

        assert!((second_second - first_second * 2.0).abs() < 0.0001);
        assert_eq!(
            source.emitted_until(1.0, 4.0, random),
            source.emitted_until(1.0, 4.0, random)
        );
    }
}
