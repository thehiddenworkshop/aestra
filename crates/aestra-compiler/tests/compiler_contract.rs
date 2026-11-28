use aestra_compiler::{
    EffectCompiler, InputEvaluationDomain, InputSourceKind, ModuleRegistry, ProjectCompileError,
};
use aestra_core::{
    ChoreographyEvent, ChoreographyEventPayload, Collider, ColliderShape, Curve, CurveKey,
    DiagnosticCode, EffectAsset, EffectClip, EffectClipSeed, EffectParameter, EffectPlaybackMode,
    Emitter, EmitterRegionId, EmitterShape, MODULE_COLLISION, MODULE_EMISSION, MODULE_INITIALIZE,
    MODULE_MOTION, MODULE_PERSISTENT, MODULE_SHAPE, MaterialId, MaterialInput, MaterialParameterId,
    MaterialProgramId, MaterialProperties, ModuleInstance, ModuleParameters, ModuleTypeId,
    ParameterId, PropertySourceValue, ScalarRange, StageKind, Value, Vec3Curve, Vec3Range,
    material::{
        MaterialEvaluationDomain, MaterialExpression, MaterialExpressionKind,
        MaterialInput as SemanticMaterialInput, MaterialInstance, MaterialParameter,
        MaterialParameterValue, MaterialProgram, MaterialProgramRef, MaterialRenderState,
        MaterialSamplerDescriptor, MaterialTextureColorSpace, MaterialTextureDescriptor,
        MaterialValue, MaterialValueType,
    },
};
use aestra_project::ProjectAssetIndex;
use aestra_runtime::{
    EffectInstance, Expression, Instruction, ParameterError, ParticleAttribute, RendererCapability,
    RendererPlanKind, RuntimeStage, ScalarSource, SimulationSeekMode, VectorSource,
};
use std::{collections::BTreeMap, sync::Arc};

const SAMPLE: &str = include_str!("../../../assets/test/effects/prism_bloom.aestra.ron");
const TEXTURED_SAMPLE: &str = include_str!("../../../assets/test/effects/ember_sigil.aestra.ron");
const FLIPBOOK_SAMPLE: &str = include_str!("../../../assets/test/effects/plasma_burst.aestra.ron");

#[test]
fn compiler_derives_portable_effect_requirements() {
    let sample = EffectAsset::from_ron(SAMPLE).unwrap();
    assert!(sample.validation_report().diagnostics.is_empty());
    let sprite = EffectCompiler::default().compile(&sample).unwrap();
    assert!(sprite.requirements.gpu_simulation);
    assert!(sprite.requirements.native_gpu_presentation);
    assert!(
        sprite
            .requirements
            .renderers
            .contains(&RendererCapability::SpriteParticles)
    );
    assert_eq!(
        sprite.requirements.max_particles,
        sprite
            .emitters
            .iter()
            .filter(|emitter| emitter.enabled)
            .map(|emitter| emitter.max_particles as usize)
            .sum::<usize>()
    );

    let flipbook = EffectCompiler::default()
        .compile(&EffectAsset::from_ron(FLIPBOOK_SAMPLE).unwrap())
        .unwrap();
    assert!(
        flipbook
            .requirements
            .renderers
            .contains(&RendererCapability::FlipbookParticles)
    );
}

#[test]
fn emitter_regions_lower_to_source_time_preserving_runtime_ranges() {
    let mut asset = EffectAsset::new("Regions", 2.0);
    let emitter = Emitter::basic_sprite("Emitter", 2.0);
    let implicit = emitter.implicit_region_id();
    asset.emitters.push(emitter);
    let original = asset.clone();
    asset.emitters[0].regions = asset.emitters[0]
        .split_timeline_region(implicit, 0.75, EmitterRegionId::from_u128(0x53))
        .unwrap();

    let compiled = EffectCompiler::default().compile(&asset).unwrap();

    assert_eq!(compiled.emitters.len(), 2);
    assert_eq!(compiled.emitters[0].start_time, 0.0);
    assert_eq!(compiled.emitters[0].source_offset, 0.0);
    assert_eq!(compiled.emitters[0].duration, 0.75);
    assert_eq!(compiled.emitters[1].start_time, 0.75);
    assert_eq!(compiled.emitters[1].source_offset, 0.75);
    assert_eq!(compiled.emitters[1].duration, 1.25);
    assert_eq!(
        compiled.emitters[0].seed_index,
        compiled.emitters[1].seed_index
    );

    let original = EffectCompiler::default().compile(&original).unwrap();
    let mut uninterrupted = Vec::new();
    let mut split = Vec::new();
    aestra_runtime::evaluate(&original, 1.5, 42, &mut uninterrupted);
    aestra_runtime::evaluate(&compiled, 1.5, 42, &mut split);
    for sample in &mut split {
        sample.emitter_index = 0;
    }
    assert_eq!(split, uninterrupted);
}

#[test]
fn builtin_registry_exposes_authoring_and_runtime_metadata() {
    let registry = ModuleRegistry::builtin();
    assert_eq!(registry.len(), 12);

    let collision = registry
        .iter()
        .find(|metadata| metadata.type_id.0 == "aestra.update.collision")
        .expect("collision metadata must be registered");
    assert_eq!(collision.display_name, "Collision");
    assert_eq!(collision.stages, [StageKind::ParticleUpdate]);

    let persistent = registry
        .iter()
        .find(|metadata| metadata.type_id.0 == "aestra.update.persistent")
        .expect("persistent solver metadata must be registered");
    assert_eq!(persistent.display_name, "Persistent State");
    assert_eq!(persistent.stages, [StageKind::ParticleUpdate]);
    assert!(
        persistent.inputs.is_empty(),
        "the persistent solver is a marker with no inputs"
    );

    let motion = registry
        .iter()
        .find(|metadata| metadata.type_id.0 == "aestra.update.motion")
        .expect("motion metadata must be registered");
    assert_eq!(motion.category, "Forces");
    assert!(motion.description.contains("gravity"));
    assert_eq!(motion.stages, [StageKind::ParticleUpdate]);
    assert!(motion.reads.contains(&ParticleAttribute::Velocity));
    assert!(motion.writes.contains(&ParticleAttribute::Position));
    assert!(motion.approximate_cost > 0);
    let gravity = &motion.inputs[0];
    assert_eq!(gravity.display_name, "Gravity");
    assert_eq!(gravity.unit, Some("units/s²"));
    assert_eq!(gravity.default_value, Value::Vec3([0.0, -18.0, 0.0]));
    assert!(!gravity.description.is_empty());
    assert_eq!(
        gravity.sources,
        [
            InputSourceKind::Constant,
            InputSourceKind::RandomRange,
            InputSourceKind::Curve(InputEvaluationDomain::ParticleLife),
        ]
    );
    let drag = motion
        .inputs
        .iter()
        .find(|input| input.name == "drag")
        .expect("motion drag metadata must be registered");
    assert_eq!(
        drag.sources,
        [
            InputSourceKind::Constant,
            InputSourceKind::RandomRange,
            InputSourceKind::Curve(InputEvaluationDomain::ParticleLife),
        ]
    );
    let turbulence = motion
        .inputs
        .iter()
        .find(|input| input.name == "turbulence")
        .expect("motion turbulence metadata must be registered");
    assert_eq!(turbulence.sources, drag.sources);

    let initialize = registry
        .iter()
        .find(|metadata| metadata.type_id.0 == "aestra.spawn.initialize")
        .expect("initialize metadata must be registered");
    assert_eq!(
        initialize.inputs[0].sources,
        [InputSourceKind::Constant, InputSourceKind::RandomRange]
    );

    let appearance = registry
        .iter()
        .find(|metadata| metadata.type_id.0 == "aestra.update.appearance")
        .expect("appearance metadata must be registered");
    assert_eq!(appearance.display_name, "Appearance");
    assert_eq!(appearance.inputs[0].display_name, "Size");
    assert_eq!(
        appearance.inputs[0].sources,
        [
            InputSourceKind::Constant,
            InputSourceKind::Curve(InputEvaluationDomain::ParticleLife),
        ]
    );
    assert_eq!(
        appearance.inputs[2].sources,
        [
            InputSourceKind::Constant,
            InputSourceKind::Gradient(InputEvaluationDomain::ParticleLife),
        ]
    );
}

#[test]
fn builtin_modules_are_analytic_and_the_class_derivation_is_correct() {
    use aestra_compiler::{
        NeighborhoodRequirement, SimulationRequirements, SynchronizationRequirement,
        TemporalRequirement,
    };
    use aestra_runtime::{SimulationClass, TemporalSemantics};

    // Every built-in stays analytic except those that deliberately declare a previous-state
    // dependency: the Persistent solver (hybrid roadmap M6), Collision (M10), Follow Field (fluid
    // F2b), Spawn From Domain (fluid F10) and Homing (host bindings HB7). Existing analytic effects — which never include those — are unaffected.
    for metadata in ModuleRegistry::builtin().iter() {
        if matches!(
            metadata.type_id.0.as_str(),
            "aestra.update.persistent"
                | "aestra.update.collision"
                | "aestra.update.follow_field"
                | "aestra.spawn.from_domain"
                | "aestra.update.homing"
                | "aestra.update.spatial_flow"
        ) {
            assert_eq!(
                metadata.simulation.derived_class(),
                SimulationClass::Stateful,
                "{} derives Stateful",
                metadata.type_id.0
            );
            assert_eq!(
                metadata.simulation.temporal_semantics(),
                TemporalSemantics::HistoryDependent
            );
            continue;
        }
        assert_eq!(
            metadata.simulation,
            SimulationRequirements::ANALYTIC,
            "{} must remain analytic",
            metadata.type_id.0
        );
        assert_eq!(
            metadata.simulation.derived_class(),
            SimulationClass::Analytic
        );
        assert_eq!(
            metadata.simulation.temporal_semantics(),
            TemporalSemantics::Direct
        );
    }

    // A previous-state dependency (with no sync/neighbourhood) derives Stateful.
    let stateful = SimulationRequirements {
        temporal: TemporalRequirement::PreviousState,
        ..Default::default()
    };
    assert_eq!(stateful.derived_class(), SimulationClass::Stateful);
    assert_eq!(
        stateful.temporal_semantics(),
        TemporalSemantics::HistoryDependent
    );

    // Any synchronization or neighbourhood requirement derives Staged, and dominates a
    // previous-state dependency.
    for staged in [
        SimulationRequirements {
            synchronization: SynchronizationRequirement::OrderedPass,
            ..Default::default()
        },
        SimulationRequirements {
            synchronization: SynchronizationRequirement::Iterative,
            ..Default::default()
        },
        SimulationRequirements {
            neighborhood: NeighborhoodRequirement::Particles,
            ..Default::default()
        },
        SimulationRequirements {
            neighborhood: NeighborhoodRequirement::Grid,
            ..Default::default()
        },
        SimulationRequirements {
            temporal: TemporalRequirement::PreviousState,
            neighborhood: NeighborhoodRequirement::Grid,
            ..Default::default()
        },
    ] {
        assert_eq!(staged.derived_class(), SimulationClass::Staged);
    }

    // Aggregating takes the stronger of each axis.
    assert_eq!(
        SimulationRequirements::ANALYTIC
            .max(stateful)
            .derived_class(),
        SimulationClass::Stateful
    );
    assert!(SimulationClass::Analytic < SimulationClass::Stateful);
    assert!(SimulationClass::Stateful < SimulationClass::Staged);
}

#[test]
fn builtin_capabilities_use_governed_namespaced_ids() {
    use aestra_core::{CAPABILITY_CPU_REFERENCE, CAPABILITY_PARTICLE_SIMULATION, CapabilityId};

    // The old closed `Capability` enum is gone: capabilities are now namespaced string IDs, one
    // capability type shared by built-ins and (future) plugins (shared-foundation S1-A2).
    for metadata in ModuleRegistry::builtin().iter() {
        // Follow Field (fluid F2b) and Spawn From Domain (fluid F10) have no CPU reference: the field
        // and emission list they read only exist on the GPU, and they say so rather than claiming a
        // capability they lack.
        let expected = if [
            aestra_core::MODULE_FOLLOW_FIELD,
            aestra_core::MODULE_SPAWN_FROM_DOMAIN,
        ]
        .contains(&metadata.type_id.0.as_str())
        {
            vec![CapabilityId::new(CAPABILITY_PARTICLE_SIMULATION)]
        } else {
            vec![
                CapabilityId::new(CAPABILITY_CPU_REFERENCE),
                CapabilityId::new(CAPABILITY_PARTICLE_SIMULATION),
            ]
        };
        assert_eq!(
            metadata.capabilities, expected,
            "{} must expose its capabilities as governed namespaced IDs",
            metadata.type_id.0
        );
    }
    // Built-in capabilities live under the core-owned `aestra.*` namespace.
    assert!(CAPABILITY_CPU_REFERENCE.starts_with("aestra."));
    assert!(CAPABILITY_PARTICLE_SIMULATION.starts_with("aestra."));
}

#[test]
fn extension_registry_hosts_builtins_registers_plugins_and_diagnoses_conflicts() {
    use aestra_compiler::{
        CapabilityRegistry, ExtensionRegistry, ModuleMetadata, RegistryConflict,
        SimulationRequirements, TemporalRequirement,
    };
    use aestra_core::{CAPABILITY_CPU_REFERENCE, CapabilityId};
    use aestra_runtime::SimulationClass;

    fn fake_module(
        type_id: &str,
        capabilities: Vec<CapabilityId>,
        simulation: SimulationRequirements,
    ) -> ModuleMetadata {
        ModuleMetadata {
            type_id: ModuleTypeId::new(type_id),
            display_name: "Fake",
            description: "A fake third-party module for tests",
            category: "Test",
            stages: vec![StageKind::ParticleUpdate],
            inputs: Vec::new(),
            reads: Vec::new(),
            writes: Vec::new(),
            tags: Vec::new(),
            capabilities,
            simulation,
            multiplicity: aestra_compiler::ModuleMultiplicity::Multiple,
            requires: None,
            schema_version: 1,
            approximate_cost: 0,
        }
    }

    // The built-in unified registry is internally consistent and hosts the built-in modules.
    let builtin = ExtensionRegistry::builtin();
    assert!(builtin.validate().is_empty());
    assert_eq!(builtin.modules.len(), 12);
    assert!(
        builtin
            .capabilities
            .contains(&CapabilityId::new(CAPABILITY_CPU_REFERENCE))
    );

    // S1-F: a fake third-party module registers through the same surface and resolves — built-ins get
    // no privileged path.
    let mut registry = ExtensionRegistry::builtin();
    let third_party = ModuleTypeId::new("org.example.test::module/spin");
    registry
        .register_module(fake_module(
            third_party.0.as_str(),
            vec![CapabilityId::new(CAPABILITY_CPU_REFERENCE)],
            SimulationRequirements::ANALYTIC,
        ))
        .expect("a fresh third-party module registers");
    assert!(registry.modules.get(&third_party).is_some());
    assert!(registry.validate().is_empty());

    // S1-F: a fake stateful module makes the compiler report Stateful — no backend needed yet.
    let stateful = fake_module(
        "org.example.test::module/collide",
        vec![CapabilityId::new(CAPABILITY_CPU_REFERENCE)],
        SimulationRequirements {
            temporal: TemporalRequirement::PreviousState,
            ..Default::default()
        },
    );
    assert_eq!(
        stateful.simulation.derived_class(),
        SimulationClass::Stateful
    );

    // Diagnostic 1 — duplicate module ID.
    assert_eq!(
        registry
            .register_module(fake_module(
                third_party.0.as_str(),
                Vec::new(),
                SimulationRequirements::ANALYTIC
            ))
            .unwrap_err(),
        RegistryConflict::DuplicateModule(third_party.clone())
    );

    // Diagnostic 2 — duplicate capability ID.
    let mut capabilities = CapabilityRegistry::builtin();
    assert_eq!(
        capabilities
            .register(CapabilityId::new(CAPABILITY_CPU_REFERENCE))
            .unwrap_err(),
        RegistryConflict::DuplicateCapability(CapabilityId::new(CAPABILITY_CPU_REFERENCE))
    );

    // Diagnostic 3 — invalid descriptor: a module referencing an unregistered capability.
    let mut invalid = ExtensionRegistry::builtin();
    let unknown = CapabilityId::new("org.example.test::capability/unknown");
    invalid
        .register_module(fake_module(
            "org.example.test::module/needs_unknown",
            vec![unknown.clone()],
            SimulationRequirements::ANALYTIC,
        ))
        .unwrap();
    assert_eq!(
        invalid.validate(),
        vec![RegistryConflict::UnknownModuleCapability {
            module: ModuleTypeId::new("org.example.test::module/needs_unknown"),
            capability: unknown,
        }]
    );
}

#[test]
fn backend_support_shape_is_agreed_for_descriptors() {
    use aestra_compiler::{BackendSupport, SupportLevel};

    // Built-in default: supported on both the CPU reference and GPU compute backends.
    assert_eq!(
        BackendSupport::default(),
        BackendSupport {
            cpu_reference: SupportLevel::Supported,
            gpu_compute: SupportLevel::Supported,
        }
    );
    // A GPU-only community compute stage declares no CPU reference (extensible plan §13.3): there is
    // no WESL-on-CPU interpreter, so it is honest about the missing backend.
    let gpu_only = BackendSupport {
        cpu_reference: SupportLevel::Unavailable,
        gpu_compute: SupportLevel::Required,
    };
    assert_ne!(gpu_only, BackendSupport::default());
}

#[test]
fn compiler_classifies_emitters_and_derives_seek_mode_from_requirements() {
    use aestra_compiler::{
        ExtensionRegistry, ModuleMetadata, SimulationRequirements, TemporalRequirement,
    };
    use aestra_core::{CAPABILITY_CPU_REFERENCE, CapabilityId, ModuleId};
    use aestra_runtime::{SimulationClass, SimulationStateLayout};

    // Existing effects are entirely analytic and keep seeking directly (no hardcoded StatelessDirect).
    let compiler = EffectCompiler::default();
    let showcase = EffectAsset::from_ron(SAMPLE).unwrap();
    for classified in compiler.classify_simulation(&showcase) {
        assert_eq!(
            classified.class,
            SimulationClass::Analytic,
            "{} should be analytic",
            classified.name
        );
        assert_eq!(classified.promoted_by, None);
    }
    let compiled_showcase = compiler.compile(&showcase).unwrap();
    assert_eq!(
        compiled_showcase.seek_mode,
        SimulationSeekMode::StatelessDirect
    );
    assert!(
        compiled_showcase
            .emitters
            .iter()
            .all(|emitter| emitter.simulation_class == SimulationClass::Analytic),
        "every compiled emitter carries the derived Analytic class"
    );
    assert!(
        compiled_showcase
            .emitters
            .iter()
            .all(|emitter| !emitter.simulation_state_layout().requires_state_buffer()),
        "analytic emitters allocate no persistent simulation-state buffer (hybrid M4)"
    );

    // Register a fake stateful module and build a mixed effect: one analytic emitter, one that uses
    // the stateful module.
    let stateful_type = "org.example.test::module/collide";
    let stateful = ModuleMetadata {
        type_id: ModuleTypeId::new(stateful_type),
        display_name: "Collide",
        description: "A fake stateful module for tests",
        category: "Test",
        stages: vec![StageKind::ParticleUpdate],
        inputs: Vec::new(),
        reads: Vec::new(),
        writes: Vec::new(),
        tags: Vec::new(),
        capabilities: vec![CapabilityId::new(CAPABILITY_CPU_REFERENCE)],
        simulation: SimulationRequirements {
            temporal: TemporalRequirement::PreviousState,
            ..Default::default()
        },
        multiplicity: aestra_compiler::ModuleMultiplicity::Multiple,
        requires: None,
        schema_version: 1,
        approximate_cost: 0,
    };
    let mut registry = ExtensionRegistry::builtin();
    registry.register_module(stateful).unwrap();
    let compiler = EffectCompiler::with_extensions(registry);

    let mut asset = EffectAsset::new("Explosion", 2.0);
    asset.emitters.push(Emitter::basic_sprite("Sparks", 2.0));
    let mut debris = Emitter::basic_sprite("Debris", 2.0);
    debris.modules.push(ModuleInstance {
        id: ModuleId::new(),
        module_type: ModuleTypeId::new(stateful_type),
        stage: StageKind::ParticleUpdate,
        enabled: true,
        parameters: ModuleParameters::Custom(BTreeMap::new()),
        property_sources: BTreeMap::new(),
        property_source_values: BTreeMap::new(),
        bindings: BTreeMap::new(),
        host_bindings: BTreeMap::new(),
        label: None,
        schema_version: None,
    });
    asset.emitters.push(debris);

    // Only the emitter that uses the stateful module is promoted, and the promoting module is named.
    let classes = compiler.classify_simulation(&asset);
    let sparks = classes.iter().find(|c| c.name == "Sparks").unwrap();
    let debris = classes.iter().find(|c| c.name == "Debris").unwrap();
    assert_eq!(sparks.class, SimulationClass::Analytic);
    assert_eq!(sparks.promoted_by, None);
    assert_eq!(debris.class, SimulationClass::Stateful);
    assert_eq!(
        debris.promoted_by,
        Some(ModuleTypeId::new(stateful_type)),
        "the stateful module is identified as the cause of promotion"
    );

    // Seek-mode derivation end-to-end: override a *built-in* module's requirement to stateful (so the
    // effect still compiles/lowers normally) — the resolved seek mode is no longer StatelessDirect.
    let mut registry = ExtensionRegistry::builtin();
    let mut motion = registry
        .modules
        .get(&ModuleTypeId::new(MODULE_MOTION))
        .unwrap()
        .clone();
    motion.simulation = SimulationRequirements {
        temporal: TemporalRequirement::PreviousState,
        ..Default::default()
    };
    registry.modules.register(motion);
    let stateful_compiler = EffectCompiler::with_extensions(registry);

    let mut stateful_effect = EffectAsset::new("Debris Field", 2.0);
    stateful_effect
        .emitters
        .push(Emitter::basic_sprite("Debris", 2.0));
    let compiled_stateful = stateful_compiler.compile(&stateful_effect).unwrap();
    assert_eq!(
        compiled_stateful.seek_mode,
        SimulationSeekMode::RestartReplay
    );
    assert!(
        compiled_stateful
            .emitters
            .iter()
            .all(|emitter| emitter.simulation_class == SimulationClass::Stateful),
        "the compiled emitter carries the derived Stateful class"
    );
    assert!(
        compiled_stateful.emitters.iter().all(|emitter| {
            let layout = emitter.simulation_state_layout();
            layout.requires_state_buffer()
                && layout.persistent == SimulationStateLayout::STATEFUL_PROTOTYPE
        }),
        "stateful emitters get the prototype persistent simulation-state layout (hybrid M4)"
    );
    // The same effect compiled with the stock (analytic) registry still seeks directly.
    assert_eq!(
        EffectCompiler::default()
            .compile(&stateful_effect)
            .unwrap()
            .seek_mode,
        SimulationSeekMode::StatelessDirect
    );
}

#[test]
fn simulation_state_layout_derivation_covers_every_class() {
    use aestra_runtime::{SimulationClass, SimulationStateLayout};

    // Analytic needs no persistent state — analytic effects allocate no simulation-state buffer.
    let analytic = SimulationStateLayout::for_class(SimulationClass::Analytic);
    assert!(!analytic.requires_state_buffer());
    assert!(analytic.persistent.is_empty());

    // Stateful and staged both get the prototype persistent set (position/velocity/age/lifetime).
    for class in [SimulationClass::Stateful, SimulationClass::Staged] {
        let layout = SimulationStateLayout::for_class(class);
        assert!(layout.requires_state_buffer());
        assert_eq!(layout.persistent, SimulationStateLayout::STATEFUL_PROTOTYPE);
        assert!(layout.transient.is_empty());
    }
}

#[test]
fn builtin_registry_instantiates_every_catalog_module() {
    let registry = ModuleRegistry::builtin();
    for metadata in registry.iter() {
        let instance = registry
            .instantiate(&metadata.type_id)
            .expect("built-in catalog entries must be authorable");
        assert_eq!(instance.module_type, metadata.type_id);
        assert!(metadata.stages.contains(&instance.stage));
        for input in &metadata.inputs {
            assert_eq!(instance.parameter_type(input.name), Some(input.value_type));
        }
    }
}

#[test]
fn complex_metadata_defaults_receive_fresh_semantic_ids() {
    let registry = ModuleRegistry::builtin();
    let appearance = registry
        .iter()
        .find(|metadata| metadata.type_id.0.ends_with("appearance"))
        .unwrap();
    let Value::Curve(first) = appearance.inputs[0].instantiate_default() else {
        panic!("size default must be a curve");
    };
    let Value::Curve(second) = appearance.inputs[0].instantiate_default() else {
        panic!("size default must be a curve");
    };
    assert!(!first.id.is_nil());
    assert_ne!(first.id, second.id);
}

#[test]
fn compiler_lowers_ordered_stages_and_records_source_locations() {
    let asset = EffectAsset::from_ron(SAMPLE).unwrap();
    let compiled = EffectCompiler::default().compile(&asset).unwrap();

    assert_eq!(compiled.source, asset.id);
    assert_eq!(compiled.seek_mode, SimulationSeekMode::StatelessDirect);
    assert_eq!(compiled.emitters.len(), asset.emitters.len());
    assert_eq!(compiled.source_map.len(), 20);
    assert!(
        compiled
            .particle_layout
            .attributes
            .contains(&ParticleAttribute::Color)
    );
    assert!(
        !compiled
            .particle_layout
            .attributes
            .contains(&ParticleAttribute::NormalizedAge)
    );
    assert!(
        compiled
            .particle_layout
            .transient_attributes
            .contains(&ParticleAttribute::NormalizedAge)
    );
    assert!(compiled.optimizations.constant_expressions > 0);
    assert!(compiled.optimizations.eliminated_attributes > 0);

    let motion = &asset.emitters[0].modules[3];
    let location = compiled.source_map.get(&motion.id).unwrap();
    assert_eq!(location.stage, RuntimeStage::ParticleUpdate);
    assert_eq!(location.instruction_index, 0);
}

#[test]
fn explicit_constant_source_controls_lowering_independently_of_curve_key_count() {
    let mut asset = EffectAsset::from_ron(SAMPLE).unwrap();
    let appearance = asset.emitters[0]
        .modules
        .iter_mut()
        .find(|module| module.module_type.0 == aestra_core::MODULE_APPEARANCE)
        .unwrap();
    let Value::Curve(authored) = appearance.parameter_value("size").unwrap() else {
        panic!("size must retain its authored curve data");
    };
    assert!(authored.keys.len() > 1);
    appearance
        .property_sources
        .insert("size".into(), InputSourceKind::Constant);

    let compiled = EffectCompiler::default().compile(&asset).unwrap();
    let Instruction::Appearance { size, .. } = compiled.emitters[0]
        .execution
        .particle_update
        .iter()
        .find(|instruction| matches!(instruction, Instruction::Appearance { .. }))
        .unwrap()
    else {
        unreachable!()
    };
    let Expression::Constant(size) = size else {
        panic!("unbound size should lower to a constant expression");
    };
    assert_eq!(size.sample(0.0), size.sample(1.0));
}

#[test]
fn spawn_rate_emitter_curve_is_preserved_and_lowered_as_a_scalar_source() {
    let mut asset = EffectAsset::from_ron(SAMPLE).unwrap();
    let emission = asset.emitters[0]
        .modules
        .iter_mut()
        .find(|module| module.module_type.0 == MODULE_EMISSION)
        .unwrap();
    let source = InputSourceKind::Curve(InputEvaluationDomain::EmitterTime);
    let curve = Curve::normalized(
        vec![CurveKey::new(0.0, 0.0), CurveKey::new(1.0, 1.0)],
        ScalarRange::new(0.0, 20.0),
    );
    emission.property_source_values.insert(
        "spawn_rate".into(),
        vec![PropertySourceValue::new(
            source,
            Value::Curve(curve.clone()),
        )],
    );
    emission
        .property_sources
        .insert("spawn_rate".into(), source);

    let compiled = EffectCompiler::default().compile(&asset).unwrap();
    let Instruction::Emit { spawn_rate, .. } = &compiled.emitters[0].execution.emitter_update[0]
    else {
        panic!("first instruction must emit particles");
    };
    let ScalarSource::Curve { value, domain } = spawn_rate else {
        panic!("spawn rate should lower as a curve source");
    };
    assert_eq!(*domain, InputEvaluationDomain::EmitterTime);
    let Expression::Constant(compiled_curve) = value else {
        panic!("unbound curve should be constant-folded");
    };
    assert_eq!(compiled_curve.sample(0.0), curve.sample(0.0));
    assert_eq!(compiled_curve.sample(1.0), curve.sample(1.0));
    assert!((compiled_curve.integral(1.0) - 10.0).abs() < 0.0001);
}

#[test]
fn spawn_rate_emitter_curve_controls_accumulated_particle_count() {
    let mut asset = EffectAsset::new("Emitter-time rate", 2.0);
    asset.playback_mode = EffectPlaybackMode::Once;
    asset
        .emitters
        .push(Emitter::basic_sprite("Emitter", asset.duration));
    let emitter = &mut asset.emitters[0];
    let emission = emitter
        .modules
        .iter_mut()
        .find(|module| module.module_type.0 == MODULE_EMISSION)
        .unwrap();
    let ModuleParameters::Emission { burst_count, .. } = &mut emission.parameters else {
        unreachable!()
    };
    *burst_count = 0;
    let source = InputSourceKind::Curve(InputEvaluationDomain::EmitterTime);
    emission
        .property_sources
        .insert("spawn_rate".into(), source);
    emission.property_source_values.insert(
        "spawn_rate".into(),
        vec![PropertySourceValue::new(
            source,
            Value::Curve(Curve::new(vec![
                CurveKey::new(0.0, 0.0),
                CurveKey::new(1.0, 20.0),
            ])),
        )],
    );
    let initialize = emitter
        .modules
        .iter_mut()
        .find(|module| module.module_type.0 == MODULE_INITIALIZE)
        .unwrap();
    initialize.bindings.remove("lifetime");
    let ModuleParameters::Initialize { lifetime, .. } = &mut initialize.parameters else {
        unreachable!()
    };
    *lifetime = ScalarRange::new(10.0, 10.0);

    let compiled = EffectCompiler::default().compile(&asset).unwrap();
    let mut particles = Vec::new();
    aestra_runtime::evaluate(&compiled, 1.0, 42, &mut particles);
    assert_eq!(particles.len(), 3);
    aestra_runtime::evaluate(&compiled, 2.0, 42, &mut particles);
    assert_eq!(particles.len(), 20);
}

#[test]
fn spawn_rate_random_range_is_deterministic_for_an_effect_seed() {
    let mut asset = EffectAsset::new("Random rate", 2.0);
    asset.playback_mode = EffectPlaybackMode::Once;
    asset
        .emitters
        .push(Emitter::basic_sprite("Emitter", asset.duration));
    let emitter = &mut asset.emitters[0];
    let emission = emitter
        .modules
        .iter_mut()
        .find(|module| module.module_type.0 == MODULE_EMISSION)
        .unwrap();
    let ModuleParameters::Emission { burst_count, .. } = &mut emission.parameters else {
        unreachable!()
    };
    *burst_count = 0;
    emission
        .property_sources
        .insert("spawn_rate".into(), InputSourceKind::RandomRange);
    emission.property_source_values.insert(
        "spawn_rate".into(),
        vec![PropertySourceValue::new(
            InputSourceKind::RandomRange,
            Value::Range(ScalarRange::new(10.0, 30.0)),
        )],
    );
    let initialize = emitter
        .modules
        .iter_mut()
        .find(|module| module.module_type.0 == MODULE_INITIALIZE)
        .unwrap();
    let ModuleParameters::Initialize { lifetime, .. } = &mut initialize.parameters else {
        unreachable!()
    };
    *lifetime = ScalarRange::new(10.0, 10.0);

    let compiled = EffectCompiler::default().compile(&asset).unwrap();
    let Instruction::Emit { spawn_rate, .. } = &compiled.emitters[0].execution.emitter_update[0]
    else {
        unreachable!()
    };
    assert_eq!(
        spawn_rate,
        &ScalarSource::RandomRange(Expression::Constant(ScalarRange::new(10.0, 30.0)))
    );
    let mut first = Vec::new();
    let mut repeated = Vec::new();
    aestra_runtime::evaluate(&compiled, 1.0, 42, &mut first);
    aestra_runtime::evaluate(&compiled, 1.0, 42, &mut repeated);
    assert_eq!(first, repeated);
    assert!((10..=30).contains(&first.len()));
}

#[test]
fn drag_sources_lower_without_losing_their_authored_values() {
    let mut asset = EffectAsset::from_ron(SAMPLE).unwrap();
    let motion = asset.emitters[0]
        .modules
        .iter_mut()
        .find(|module| module.module_type.0 == MODULE_MOTION)
        .unwrap();
    let source = InputSourceKind::Curve(InputEvaluationDomain::ParticleLife);
    let curve = Curve::normalized(
        vec![CurveKey::new(0.0, 0.0), CurveKey::new(1.0, 1.0)],
        ScalarRange::new(0.0, 4.0),
    );
    motion.property_sources.insert("drag".into(), source);
    motion.property_source_values.insert(
        "drag".into(),
        vec![PropertySourceValue::new(
            source,
            Value::Curve(curve.clone()),
        )],
    );

    let compiled = EffectCompiler::default().compile(&asset).unwrap();
    let Instruction::Motion { drag, .. } = compiled.emitters[0]
        .execution
        .particle_update
        .iter()
        .find(|instruction| matches!(instruction, Instruction::Motion { .. }))
        .unwrap()
    else {
        unreachable!()
    };
    let ScalarSource::Curve { value, domain } = drag else {
        panic!("drag should lower as a curve source");
    };
    assert_eq!(*domain, InputEvaluationDomain::ParticleLife);
    let Expression::Constant(compiled_curve) = value else {
        panic!("unbound drag curve should be constant-folded");
    };
    assert_eq!(compiled_curve.sample(0.0), curve.sample(0.0));
    assert_eq!(compiled_curve.sample(1.0), curve.sample(1.0));

    let mut asset = EffectAsset::from_ron(SAMPLE).unwrap();
    let motion = asset.emitters[0]
        .modules
        .iter_mut()
        .find(|module| module.module_type.0 == MODULE_MOTION)
        .unwrap();
    motion
        .property_sources
        .insert("drag".into(), InputSourceKind::RandomRange);
    motion.property_source_values.insert(
        "drag".into(),
        vec![PropertySourceValue::new(
            InputSourceKind::RandomRange,
            Value::Range(ScalarRange::new(0.25, 1.5)),
        )],
    );
    let compiled = EffectCompiler::default().compile(&asset).unwrap();
    let Instruction::Motion { drag, .. } = compiled.emitters[0]
        .execution
        .particle_update
        .iter()
        .find(|instruction| matches!(instruction, Instruction::Motion { .. }))
        .unwrap()
    else {
        unreachable!()
    };
    assert_eq!(
        drag,
        &ScalarSource::RandomRange(Expression::Constant(ScalarRange::new(0.25, 1.5)))
    );
}

#[test]
fn gravity_sources_lower_without_losing_their_authored_channels() {
    let mut asset = EffectAsset::from_ron(SAMPLE).unwrap();
    let motion = asset.emitters[0]
        .modules
        .iter_mut()
        .find(|module| module.module_type.0 == MODULE_MOTION)
        .unwrap();
    let source = InputSourceKind::Curve(InputEvaluationDomain::ParticleLife);
    let curves = Vec3Curve {
        curves: [
            Curve::normalized(
                vec![CurveKey::new(0.0, 0.0), CurveKey::new(1.0, 1.0)],
                ScalarRange::new(-2.0, 4.0),
            ),
            Curve::normalized(
                vec![CurveKey::new(0.0, 1.0), CurveKey::new(1.0, 0.0)],
                ScalarRange::new(-8.0, 2.0),
            ),
            Curve::normalized(
                vec![CurveKey::new(0.0, 0.25), CurveKey::new(1.0, 0.75)],
                ScalarRange::new(0.0, 12.0),
            ),
        ],
    };
    motion.property_sources.insert("gravity".into(), source);
    motion.property_source_values.insert(
        "gravity".into(),
        vec![PropertySourceValue::new(
            source,
            Value::Vec3Curve(curves.clone()),
        )],
    );

    let compiled = EffectCompiler::default().compile(&asset).unwrap();
    let Instruction::Motion { gravity, .. } = compiled.emitters[0]
        .execution
        .particle_update
        .iter()
        .find(|instruction| matches!(instruction, Instruction::Motion { .. }))
        .unwrap()
    else {
        unreachable!()
    };
    let VectorSource::Curve { value, domain } = gravity else {
        panic!("gravity should lower as an XYZ curve source");
    };
    assert_eq!(*domain, InputEvaluationDomain::ParticleLife);
    let Expression::Constant(compiled_curves) = value else {
        panic!("unbound gravity curves should be constant-folded");
    };
    assert_eq!(compiled_curves.sample(0.5), curves.sample(0.5));

    let mut asset = EffectAsset::from_ron(SAMPLE).unwrap();
    let motion = asset.emitters[0]
        .modules
        .iter_mut()
        .find(|module| module.module_type.0 == MODULE_MOTION)
        .unwrap();
    let range = Vec3Range::new([-4.0, -8.0, 1.0], [5.0, 2.0, 9.0]);
    motion
        .property_sources
        .insert("gravity".into(), InputSourceKind::RandomRange);
    motion.property_source_values.insert(
        "gravity".into(),
        vec![PropertySourceValue::new(
            InputSourceKind::RandomRange,
            Value::Vec3Range(range),
        )],
    );
    let compiled = EffectCompiler::default().compile(&asset).unwrap();
    let Instruction::Motion { gravity, .. } = compiled.emitters[0]
        .execution
        .particle_update
        .iter()
        .find(|instruction| matches!(instruction, Instruction::Motion { .. }))
        .unwrap()
    else {
        unreachable!()
    };
    assert_eq!(
        gravity,
        &VectorSource::RandomRange(Expression::Constant(range))
    );
}

#[test]
fn turbulence_sources_lower_without_losing_their_authored_values() {
    let mut asset = EffectAsset::from_ron(SAMPLE).unwrap();
    let motion = asset.emitters[0]
        .modules
        .iter_mut()
        .find(|module| module.module_type.0 == MODULE_MOTION)
        .unwrap();
    let source = InputSourceKind::Curve(InputEvaluationDomain::ParticleLife);
    let curve = Curve::normalized(
        vec![CurveKey::new(0.0, 0.0), CurveKey::new(1.0, 1.0)],
        ScalarRange::new(0.0, 6.0),
    );
    motion.property_sources.insert("turbulence".into(), source);
    motion.property_source_values.insert(
        "turbulence".into(),
        vec![PropertySourceValue::new(
            source,
            Value::Curve(curve.clone()),
        )],
    );

    let compiled = EffectCompiler::default().compile(&asset).unwrap();
    let Instruction::Motion { turbulence, .. } = compiled.emitters[0]
        .execution
        .particle_update
        .iter()
        .find(|instruction| matches!(instruction, Instruction::Motion { .. }))
        .unwrap()
    else {
        unreachable!()
    };
    let ScalarSource::Curve { value, domain } = turbulence else {
        panic!("turbulence should lower as a curve source");
    };
    assert_eq!(*domain, InputEvaluationDomain::ParticleLife);
    let Expression::Constant(compiled_curve) = value else {
        panic!("unbound turbulence curve should be constant-folded");
    };
    assert_eq!(compiled_curve.sample(0.0), curve.sample(0.0));
    assert_eq!(compiled_curve.sample(1.0), curve.sample(1.0));

    let mut asset = EffectAsset::from_ron(SAMPLE).unwrap();
    let motion = asset.emitters[0]
        .modules
        .iter_mut()
        .find(|module| module.module_type.0 == MODULE_MOTION)
        .unwrap();
    motion
        .property_sources
        .insert("turbulence".into(), InputSourceKind::RandomRange);
    motion.property_source_values.insert(
        "turbulence".into(),
        vec![PropertySourceValue::new(
            InputSourceKind::RandomRange,
            Value::Range(ScalarRange::new(1.0, 5.0)),
        )],
    );
    let compiled = EffectCompiler::default().compile(&asset).unwrap();
    let Instruction::Motion { turbulence, .. } = compiled.emitters[0]
        .execution
        .particle_update
        .iter()
        .find(|instruction| matches!(instruction, Instruction::Motion { .. }))
        .unwrap()
    else {
        unreachable!()
    };
    assert_eq!(
        turbulence,
        &ScalarSource::RandomRange(Expression::Constant(ScalarRange::new(1.0, 5.0)))
    );
}

fn configured_motion_effect() -> EffectAsset {
    let mut asset = EffectAsset::new("Variable motion", 2.0);
    asset.playback_mode = EffectPlaybackMode::Once;
    asset
        .emitters
        .push(Emitter::basic_sprite("Emitter", asset.duration));
    let emitter = &mut asset.emitters[0];
    emitter.max_particles = 8;
    for module in &mut emitter.modules {
        module.bindings.clear();
    }
    let emission = emitter
        .modules
        .iter_mut()
        .find(|module| module.module_type.0 == MODULE_EMISSION)
        .unwrap();
    let ModuleParameters::Emission {
        spawn_rate,
        burst_count,
    } = &mut emission.parameters
    else {
        unreachable!()
    };
    *spawn_rate = 0.0;
    *burst_count = 2;
    let shape = emitter
        .modules
        .iter_mut()
        .find(|module| module.module_type.0 == MODULE_SHAPE)
        .unwrap();
    shape.parameters = ModuleParameters::Shape {
        shape: EmitterShape::Point,
    };
    let initialize = emitter
        .modules
        .iter_mut()
        .find(|module| module.module_type.0 == MODULE_INITIALIZE)
        .unwrap();
    initialize.parameters = ModuleParameters::Initialize {
        velocity_distribution: aestra_core::VelocityDistribution::LegacyCone,
        lifetime: ScalarRange::new(2.0, 2.0),
        speed: ScalarRange::new(10.0, 10.0),
        direction: [1.0, 0.0, 0.0],
        spread_degrees: 0.0,
        angular_velocity: ScalarRange::new(0.0, 0.0),
    };
    let motion = emitter
        .modules
        .iter_mut()
        .find(|module| module.module_type.0 == MODULE_MOTION)
        .unwrap();
    motion.parameters = ModuleParameters::Motion {
        gravity: [0.0; 3],
        drag: 0.0,
        turbulence: 0.0,
    };
    asset
}

#[test]
fn gravity_curve_and_random_range_control_xyz_motion_deterministically() {
    let curve_value = [2.0, -4.0, 6.0];
    let mut curve_asset = configured_motion_effect();
    let motion = curve_asset.emitters[0]
        .modules
        .iter_mut()
        .find(|module| module.module_type.0 == MODULE_MOTION)
        .unwrap();
    let curve_source = InputSourceKind::Curve(InputEvaluationDomain::ParticleLife);
    motion
        .property_sources
        .insert("gravity".into(), curve_source);
    motion.property_source_values.insert(
        "gravity".into(),
        vec![PropertySourceValue::new(
            curve_source,
            Value::Vec3Curve(Vec3Curve::constant(curve_value)),
        )],
    );
    let compiled = EffectCompiler::default().compile(&curve_asset).unwrap();
    let mut curve_particles = Vec::new();
    aestra_runtime::evaluate(&compiled, 1.0, 42, &mut curve_particles);

    let mut constant_asset = configured_motion_effect();
    let motion = constant_asset.emitters[0]
        .modules
        .iter_mut()
        .find(|module| module.module_type.0 == MODULE_MOTION)
        .unwrap();
    let ModuleParameters::Motion { gravity, .. } = &mut motion.parameters else {
        unreachable!()
    };
    *gravity = curve_value;
    let compiled = EffectCompiler::default().compile(&constant_asset).unwrap();
    let mut constant_particles = Vec::new();
    aestra_runtime::evaluate(&compiled, 1.0, 42, &mut constant_particles);
    assert_eq!(curve_particles, constant_particles);

    let mut random_asset = configured_motion_effect();
    let motion = random_asset.emitters[0]
        .modules
        .iter_mut()
        .find(|module| module.module_type.0 == MODULE_MOTION)
        .unwrap();
    motion
        .property_sources
        .insert("gravity".into(), InputSourceKind::RandomRange);
    motion.property_source_values.insert(
        "gravity".into(),
        vec![PropertySourceValue::new(
            InputSourceKind::RandomRange,
            Value::Vec3Range(Vec3Range::new([-8.0, -6.0, -4.0], [8.0, 6.0, 4.0])),
        )],
    );
    let compiled = EffectCompiler::default().compile(&random_asset).unwrap();
    let mut first = Vec::new();
    let mut repeated = Vec::new();
    aestra_runtime::evaluate(&compiled, 1.0, 42, &mut first);
    aestra_runtime::evaluate(&compiled, 1.0, 42, &mut repeated);
    assert_eq!(first, repeated);
    assert_eq!(first.len(), 2);
    assert_ne!(first[0].position, first[1].position);
}

#[test]
fn drag_curve_and_random_range_control_particle_motion_deterministically() {
    let mut curve_asset = configured_motion_effect();
    let motion = curve_asset.emitters[0]
        .modules
        .iter_mut()
        .find(|module| module.module_type.0 == MODULE_MOTION)
        .unwrap();
    let curve_source = InputSourceKind::Curve(InputEvaluationDomain::ParticleLife);
    motion.property_sources.insert("drag".into(), curve_source);
    motion.property_source_values.insert(
        "drag".into(),
        vec![PropertySourceValue::new(
            curve_source,
            Value::Curve(Curve::normalized(
                vec![CurveKey::new(0.0, 0.0), CurveKey::new(1.0, 1.0)],
                ScalarRange::new(0.0, 4.0),
            )),
        )],
    );
    let compiled = EffectCompiler::default().compile(&curve_asset).unwrap();
    let mut curve_particles = Vec::new();
    aestra_runtime::evaluate(&compiled, 1.0, 42, &mut curve_particles);
    assert_eq!(curve_particles.len(), 2);
    let expected_travel = 10.0 * (1.0 - (-2.0_f32).exp()) / 2.0;
    assert!((curve_particles[0].position[0] - expected_travel).abs() < 0.0001);

    let mut random_asset = configured_motion_effect();
    let motion = random_asset.emitters[0]
        .modules
        .iter_mut()
        .find(|module| module.module_type.0 == MODULE_MOTION)
        .unwrap();
    motion
        .property_sources
        .insert("drag".into(), InputSourceKind::RandomRange);
    motion.property_source_values.insert(
        "drag".into(),
        vec![PropertySourceValue::new(
            InputSourceKind::RandomRange,
            Value::Range(ScalarRange::new(0.25, 4.0)),
        )],
    );
    let compiled = EffectCompiler::default().compile(&random_asset).unwrap();
    let mut first = Vec::new();
    let mut repeated = Vec::new();
    aestra_runtime::evaluate(&compiled, 1.0, 42, &mut first);
    aestra_runtime::evaluate(&compiled, 1.0, 42, &mut repeated);
    assert_eq!(first, repeated);
    assert_eq!(first.len(), 2);
    assert_ne!(first[0].position[0], first[1].position[0]);
}

#[test]
fn turbulence_curve_and_random_range_control_particle_motion_deterministically() {
    let mut curve_asset = configured_motion_effect();
    let motion = curve_asset.emitters[0]
        .modules
        .iter_mut()
        .find(|module| module.module_type.0 == MODULE_MOTION)
        .unwrap();
    let curve_source = InputSourceKind::Curve(InputEvaluationDomain::ParticleLife);
    motion
        .property_sources
        .insert("turbulence".into(), curve_source);
    motion.property_source_values.insert(
        "turbulence".into(),
        vec![PropertySourceValue::new(
            curve_source,
            Value::Curve(Curve::normalized(
                vec![CurveKey::new(0.0, 0.0), CurveKey::new(1.0, 1.0)],
                ScalarRange::new(0.0, 4.0),
            )),
        )],
    );
    let compiled = EffectCompiler::default().compile(&curve_asset).unwrap();
    let mut curve_particles = Vec::new();
    aestra_runtime::evaluate(&compiled, 1.0, 42, &mut curve_particles);

    let mut constant_asset = configured_motion_effect();
    let motion = constant_asset.emitters[0]
        .modules
        .iter_mut()
        .find(|module| module.module_type.0 == MODULE_MOTION)
        .unwrap();
    let ModuleParameters::Motion { turbulence, .. } = &mut motion.parameters else {
        unreachable!()
    };
    *turbulence = 2.0;
    let compiled = EffectCompiler::default().compile(&constant_asset).unwrap();
    let mut constant_particles = Vec::new();
    aestra_runtime::evaluate(&compiled, 1.0, 42, &mut constant_particles);
    assert_eq!(curve_particles, constant_particles);

    let mut random_asset = configured_motion_effect();
    let motion = random_asset.emitters[0]
        .modules
        .iter_mut()
        .find(|module| module.module_type.0 == MODULE_MOTION)
        .unwrap();
    motion
        .property_sources
        .insert("turbulence".into(), InputSourceKind::RandomRange);
    motion.property_source_values.insert(
        "turbulence".into(),
        vec![PropertySourceValue::new(
            InputSourceKind::RandomRange,
            Value::Range(ScalarRange::new(1.0, 5.0)),
        )],
    );
    let compiled = EffectCompiler::default().compile(&random_asset).unwrap();
    let mut first = Vec::new();
    let mut repeated = Vec::new();
    aestra_runtime::evaluate(&compiled, 1.0, 42, &mut first);
    aestra_runtime::evaluate(&compiled, 1.0, 42, &mut repeated);
    assert_eq!(first, repeated);
    assert_eq!(first.len(), 2);
}

#[test]
fn compiler_uses_the_active_source_specific_range_and_curve_values() {
    let mut asset = EffectAsset::from_ron(SAMPLE).unwrap();
    let emitter = &mut asset.emitters[0];
    let initialize = emitter
        .modules
        .iter_mut()
        .find(|module| module.module_type.0 == MODULE_INITIALIZE)
        .unwrap();
    initialize.bindings.remove("lifetime");
    initialize
        .property_sources
        .insert("lifetime".into(), InputSourceKind::RandomRange);
    initialize.property_source_values.insert(
        "lifetime".into(),
        vec![PropertySourceValue::new(
            InputSourceKind::RandomRange,
            Value::Range(ScalarRange::new(9.0, 10.0)),
        )],
    );
    let appearance = emitter
        .modules
        .iter_mut()
        .find(|module| module.module_type.0 == aestra_core::MODULE_APPEARANCE)
        .unwrap();
    appearance.bindings.remove("size");
    let curve_source = InputSourceKind::Curve(InputEvaluationDomain::ParticleLife);
    appearance
        .property_sources
        .insert("size".into(), curve_source);
    appearance.property_source_values.insert(
        "size".into(),
        vec![PropertySourceValue::new(
            curve_source,
            Value::Curve(Curve::new(vec![
                CurveKey::new(0.0, 7.0),
                CurveKey::new(1.0, 8.0),
            ])),
        )],
    );

    let compiled = EffectCompiler::default().compile(&asset).unwrap();
    let Instruction::Initialize { lifetime, .. } = compiled.emitters[0]
        .execution
        .particle_spawn
        .iter()
        .find(|instruction| matches!(instruction, Instruction::Initialize { .. }))
        .unwrap()
    else {
        unreachable!()
    };
    assert_eq!(lifetime, &Expression::Constant(ScalarRange::new(9.0, 10.0)));
    let Instruction::Appearance { size, .. } = compiled.emitters[0]
        .execution
        .particle_update
        .iter()
        .find(|instruction| matches!(instruction, Instruction::Appearance { .. }))
        .unwrap()
    else {
        unreachable!()
    };
    let Expression::Constant(size) = size else {
        unreachable!()
    };
    assert_eq!(size.sample(0.0), 7.0);
    assert_eq!(size.sample(1.0), 8.0);
}

#[test]
fn compiler_resolves_texture_assets_into_renderer_plans() {
    let asset = EffectAsset::from_ron(TEXTURED_SAMPLE).unwrap();
    let compiled = EffectCompiler::default().compile(&asset).unwrap();
    let renderer = compiled.emitters[0]
        .renderers
        .iter()
        .find(|renderer| {
            compiled
                .material(renderer.material)
                .is_some_and(|material| material.texture.is_some())
        })
        .unwrap();
    let material = compiled.material(renderer.material).unwrap();
    let texture = material.texture.expect("example material must be textured");
    let registered = compiled
        .assets
        .iter()
        .find(|asset| asset.source == texture)
        .unwrap();

    assert_eq!(registered.path, "textures/ember_spark.png");
    assert_eq!(material.uv, aestra_core::UvRect::FULL);
}

#[test]
fn compiler_lowers_imported_flipbook_renderer_metadata() {
    let asset = EffectAsset::from_ron(FLIPBOOK_SAMPLE).unwrap();
    let compiled = EffectCompiler::default().compile(&asset).unwrap();
    let renderer = &compiled.emitters[0].renderers[0];
    let RendererPlanKind::Flipbook {
        flipbook,
        time_source,
        playback,
        random_start,
    } = renderer.kind
    else {
        panic!("example must compile to a flipbook renderer");
    };
    let definition = compiled.flipbook(flipbook).unwrap();
    assert_eq!(definition.frames.len(), 4);
    assert_eq!(definition.frame_rate, 8.0);
    assert!(definition.frame_ends.is_empty());
    assert_eq!(time_source, aestra_core::FlipbookTimeSource::ParticleAge);
    assert_eq!(playback, aestra_core::FlipbookPlaybackMode::Forward);
    assert!(random_start);
    assert_eq!(compiled.assets[0].source, definition.texture);

    let mut timed = asset;
    timed.flipbooks[0].frame_durations = vec![0.125, 0.25, 0.5, 0.125];
    let timed = EffectAsset::from_ron(&timed.to_pretty_ron().unwrap()).unwrap();
    let compiled = EffectCompiler::default().compile(&timed).unwrap();
    assert_eq!(compiled.flipbooks[0].frame_ends, [0.125, 0.375, 0.875, 1.0]);

    for durations in [
        vec![0.125; 3],
        vec![0.125, 0.0, 0.5, 0.125],
        vec![0.125, f32::NAN, 0.5, 0.125],
        vec![1.0e20, 0.001, 0.5, 0.125],
    ] {
        let mut invalid = timed.clone();
        invalid.flipbooks[0].frame_durations = durations;
        assert!(invalid.validate().is_err());
        assert!(EffectCompiler::default().compile(&invalid).is_err());
    }
}

#[test]
fn unregistered_modules_produce_targeted_diagnostics() {
    let mut asset = EffectAsset::new("Unknown module", 1.0);
    let mut emitter = Emitter::basic_sprite("Emitter", 1.0);
    emitter.modules.push(ModuleInstance {
        id: aestra_core::ModuleId::new(),
        module_type: ModuleTypeId::new("example.custom.warp"),
        stage: StageKind::ParticleUpdate,
        enabled: true,
        parameters: ModuleParameters::Custom(BTreeMap::new()),
        property_sources: BTreeMap::new(),
        property_source_values: BTreeMap::new(),
        bindings: BTreeMap::new(),
        host_bindings: BTreeMap::new(),
        label: None,
        schema_version: None,
    });
    asset.emitters.push(emitter);

    let error = EffectCompiler::default().compile(&asset).unwrap_err();
    assert!(error.report().diagnostics.iter().any(|diagnostic| {
        diagnostic.code == DiagnosticCode::UnknownModule
            && diagnostic.path.ends_with("modules[5].module_type")
    }));
}

#[test]
fn runtime_instances_are_deterministic_per_seed() {
    let asset = EffectAsset::from_ron(SAMPLE).unwrap();
    let compiled = Arc::new(EffectCompiler::default().compile(&asset).unwrap());
    let mut first = EffectInstance::with_seed(compiled.clone(), 42);
    let mut second = EffectInstance::with_seed(compiled.clone(), 42);
    let mut other = EffectInstance::with_seed(compiled, 7);
    first.seek(0.75);
    second.seek(0.75);
    other.seek(0.75);

    let mut first_samples = Vec::new();
    let mut second_samples = Vec::new();
    let mut other_samples = Vec::new();
    first.evaluate(&mut first_samples);
    second.evaluate(&mut second_samples);
    other.evaluate(&mut other_samples);

    assert_eq!(first_samples, second_samples);
    assert_ne!(first_samples, other_samples);
}

#[test]
fn checkpoint_context_survives_seeks_but_not_simulation_edits() {
    let (mut asset, parameter) = parameterized_effect(true);
    asset.playback_mode = EffectPlaybackMode::LoopRestart;
    let mut instance =
        EffectInstance::new(Arc::new(EffectCompiler::default().compile(&asset).unwrap()));
    let revision = instance.history_revision();
    instance.seek(0.5);
    instance.seek(0.1);
    instance.restart();
    instance.advance(asset.duration + 0.1);
    instance.advance(-0.05);
    instance.advance_with_choreography_events(asset.duration * 2.0, &mut Vec::new());
    assert_eq!(instance.history_revision(), revision);
    assert_ne!(instance.history_epoch(), 0);
    instance.set_seed(42);
    assert_eq!(instance.history_revision(), revision + 1);
    instance.set_seed(42);
    assert_eq!(instance.history_revision(), revision + 1);
    instance
        .set_parameter(parameter, Value::Scalar(20.0))
        .unwrap();
    assert_eq!(instance.history_revision(), revision + 2);
    instance.clear_parameter(parameter).unwrap();
    assert_eq!(instance.history_revision(), revision + 3);
    instance.invalidate_history();
    assert_eq!(instance.history_revision(), revision + 4);
}

#[test]
fn choreography_events_compile_and_dispatch_deterministically_across_loop_boundaries() {
    let mut asset = EffectAsset::new("Event dispatch", 2.0);
    asset.playback_mode = EffectPlaybackMode::LoopRestart;
    asset.choreography_events = vec![
        ChoreographyEvent::new(
            "Begin",
            0.0,
            ChoreographyEventPayload::GameplayNotify {
                topic: "effect.begin".into(),
            },
        ),
        ChoreographyEvent::new(
            "Shake",
            0.5,
            ChoreographyEventPayload::CameraShake { intensity: 0.75 },
        ),
        ChoreographyEvent::new(
            "Sound",
            1.5,
            ChoreographyEventPayload::PlaySound {
                cue: "impact".into(),
            },
        ),
    ];
    let compiled = Arc::new(EffectCompiler::default().compile(&asset).unwrap());
    assert_eq!(compiled.choreography_events.len(), 3);

    let mut instance = EffectInstance::new(compiled);
    let mut dispatched = Vec::new();
    instance.advance_with_choreography_events(0.75, &mut dispatched);
    assert_eq!(
        dispatched
            .iter()
            .map(|event| event.name.as_str())
            .collect::<Vec<_>>(),
        ["Begin", "Shake"]
    );

    instance.advance_with_choreography_events(1.5, &mut dispatched);
    assert_eq!(
        dispatched
            .iter()
            .map(|event| event.name.as_str())
            .collect::<Vec<_>>(),
        ["Sound", "Begin"]
    );
    assert!((instance.time() - 0.25).abs() < 0.000_1);
    assert!(matches!(
        dispatched[1].payload,
        ChoreographyEventPayload::GameplayNotify { ref topic } if topic == "effect.begin"
    ));
}

#[test]
fn exposed_bindings_update_instances_without_recompiling() {
    let (asset, parameter_id) = parameterized_effect(true);
    let compiled = Arc::new(EffectCompiler::default().compile(&asset).unwrap());
    assert_eq!(compiled.parameters.len(), 1);
    assert_eq!(compiled.optimizations.runtime_parameter_reads, 1);
    let emission = &compiled.emitters[0].execution.emitter_update[0];
    assert!(matches!(
        emission,
        Instruction::Emit {
            spawn_rate: ScalarSource::Constant(Expression::Parameter(_)),
            ..
        }
    ));

    let mut instance = EffectInstance::new(compiled);
    instance.seek(0.5);
    let mut default_samples = Vec::new();
    instance.evaluate(&mut default_samples);

    instance
        .set_parameter(parameter_id, Value::Scalar(20.0))
        .unwrap();
    let mut overridden_samples = Vec::new();
    instance.evaluate(&mut overridden_samples);
    assert_eq!(default_samples.len(), 2);
    assert_eq!(overridden_samples.len(), 10);
    assert_eq!(instance.overridden_parameters().count(), 1);

    let error = instance
        .set_parameter(parameter_id, Value::Vec2([1.0, 2.0]))
        .unwrap_err();
    assert!(matches!(error, ParameterError::TypeMismatch { .. }));

    instance.clear_parameter(parameter_id).unwrap();
    let mut restored_samples = Vec::new();
    instance.evaluate(&mut restored_samples);
    assert_eq!(restored_samples, default_samples);
}

#[test]
fn non_exposed_bindings_are_constant_folded() {
    let (asset, _) = parameterized_effect(false);
    let compiled = EffectCompiler::default().compile(&asset).unwrap();
    assert!(compiled.parameters.is_empty());
    assert_eq!(compiled.optimizations.runtime_parameter_reads, 0);
    let Instruction::Emit { spawn_rate, .. } = &compiled.emitters[0].execution.emitter_update[0]
    else {
        panic!("first instruction must emit particles");
    };
    let ScalarSource::Constant(spawn_rate) = spawn_rate else {
        panic!("spawn rate should remain constant");
    };
    assert_eq!(spawn_rate.constant_value(), Some(&4.0));
}

#[test]
fn material_inputs_bind_to_runtime_parameters() {
    let mut asset = EffectAsset::new("Parameterized Material", 1.0);
    let parameter = EffectParameter {
        id: ParameterId::new(),
        name: "Edge Softness".into(),
        default: Value::Scalar(0.25),
        exposed: true,
    };
    let parameter_id = parameter.id;
    let MaterialProperties::Sprite { softness, .. } = &mut asset.materials[0].properties;
    *softness = MaterialInput::Parameter(parameter_id);
    asset.parameters.push(parameter);
    asset.emitters.push(Emitter::basic_sprite("Emitter", 1.0));

    let compiled = Arc::new(EffectCompiler::default().compile(&asset).unwrap());
    let material_id = asset.materials[0].id;
    assert!(matches!(
        compiled.material(material_id).unwrap().softness,
        Expression::Parameter(_)
    ));
    assert_eq!(compiled.optimizations.runtime_parameter_reads, 1);

    let mut instance = EffectInstance::new(compiled);
    assert_eq!(
        *instance
            .effect()
            .material(material_id)
            .unwrap()
            .softness
            .resolve(instance.parameter_values()),
        0.25
    );
    instance
        .set_parameter(parameter_id, Value::Scalar(0.8))
        .unwrap();
    assert_eq!(
        *instance
            .effect()
            .material(material_id)
            .unwrap()
            .softness
            .resolve(instance.parameter_values()),
        0.8
    );
}

fn parameterized_effect(exposed: bool) -> (EffectAsset, ParameterId) {
    let mut asset = EffectAsset::new("Parameterized", 2.0);
    let parameter = EffectParameter {
        id: ParameterId::new(),
        name: "Spawn Rate".into(),
        default: Value::Scalar(4.0),
        exposed,
    };
    let parameter_id = parameter.id;
    let mut emitter = Emitter::basic_sprite("Emitter", 2.0);
    *emitter.burst_count_mut() = 0;
    *emitter.lifetime_mut() = ScalarRange::new(2.0, 2.0);
    emitter
        .modules
        .iter_mut()
        .find(|module| module.module_type.0 == MODULE_EMISSION)
        .unwrap()
        .bindings
        .insert("spawn_rate".into(), parameter_id);
    asset.parameters.push(parameter);
    asset.emitters.push(emitter);
    (asset, parameter_id)
}

#[test]
fn project_compilation_resolves_and_executes_timed_child_effects() {
    let temporary = tempfile::tempdir().unwrap();
    let mut child = EffectAsset::new("Child", 1.0);
    child
        .emitters
        .push(Emitter::basic_sprite("Child emitter", 1.0));
    child
        .save_ron(temporary.path().join("child.aestra.ron"))
        .unwrap();

    let mut root = EffectAsset::new("Root", 2.0);
    let mut clip = EffectClip::new(child.id, 0.5, 1.0);
    clip.source_offset = 0.1;
    clip.seed = EffectClipSeed::Fixed(77);
    let clip_id = clip.id;
    root.effect_clips.push(clip);

    let project = EffectCompiler::default()
        .compile_project(&root, &ProjectAssetIndex::scan(temporary.path()))
        .unwrap();
    assert_eq!(project.dependencies.len(), 1);
    assert_eq!(project.root.effect_clips[0].source.id, child.id);

    let mut before = Vec::new();
    project.evaluate(0.25, 1, &mut before);
    assert!(before.is_empty());

    let mut first = Vec::new();
    let mut second = Vec::new();
    project.evaluate(0.75, 1, &mut first);
    project.evaluate(0.75, 999, &mut second);
    assert!(!first.is_empty());
    assert_eq!(first, second);
    assert!(first.iter().all(|sample| {
        sample.effect == child.id && sample.instance_path.as_slice() == [clip_id]
    }));
}

#[test]
fn project_compilation_carries_semantic_materials_and_their_parameter_bindings() {
    let temporary = tempfile::tempdir().unwrap();
    let effect_parameter = EffectParameter {
        id: ParameterId::from_u128(0xD001),
        name: "Material intensity".into(),
        default: Value::Scalar(2.0),
        exposed: true,
    };
    let material_parameter = MaterialParameterId::from_u128(0xD002);
    let static_tint_parameter = MaterialParameterId::from_u128(0xD005);
    let static_branch_parameter = MaterialParameterId::from_u128(0xD006);
    let texture_parameter = MaterialParameterId::from_u128(0xD007);
    let mut program = MaterialProgram::additive_sprite("Compiled semantic material");
    program.id = MaterialProgramId::from_u128(0xD003);
    program.parameters.push(MaterialParameter {
        id: material_parameter,
        name: "Intensity".into(),
        value_type: MaterialValueType::Float,
        evaluation_domain: MaterialEvaluationDomain::Effect,
        default: Some(MaterialValue::Float(1.0)),
    });
    program.parameters.push(MaterialParameter {
        id: static_tint_parameter,
        name: "Static tint".into(),
        value_type: MaterialValueType::Color,
        evaluation_domain: MaterialEvaluationDomain::ShaderStatic,
        default: Some(MaterialValue::ColorSrgb([0.25, 0.5, 1.0, 1.0])),
    });
    program.parameters.push(MaterialParameter {
        id: static_branch_parameter,
        name: "Use effect time".into(),
        value_type: MaterialValueType::Bool,
        evaluation_domain: MaterialEvaluationDomain::ShaderStatic,
        default: Some(MaterialValue::Bool(false)),
    });
    program.parameters.push(MaterialParameter {
        id: texture_parameter,
        name: "Texture".into(),
        value_type: MaterialValueType::Texture2D(MaterialTextureDescriptor {
            color_space: MaterialTextureColorSpace::SrgbColor,
            sampler: MaterialSamplerDescriptor::default(),
        }),
        evaluation_domain: MaterialEvaluationDomain::Instance,
        default: Some(MaterialValue::Texture2D(aestra_core::AssetId::from_u128(
            0xD008,
        ))),
    });
    let particle_color = aestra_core::MaterialExpressionId::from_u128(0xD010);
    let tint = aestra_core::MaterialExpressionId::from_u128(0xD011);
    let first_product = aestra_core::MaterialExpressionId::from_u128(0xD012);
    let second_product = aestra_core::MaterialExpressionId::from_u128(0xD013);
    let combined = aestra_core::MaterialExpressionId::from_u128(0xD014);
    let branch_condition = aestra_core::MaterialExpressionId::from_u128(0xD015);
    let effect_time = aestra_core::MaterialExpressionId::from_u128(0xD016);
    let selected_alpha = aestra_core::MaterialExpressionId::from_u128(0xD017);
    let texture = aestra_core::MaterialExpressionId::from_u128(0xD018);
    let uv = aestra_core::MaterialExpressionId::from_u128(0xD019);
    let first_sample = aestra_core::MaterialExpressionId::from_u128(0xD01A);
    let second_sample = aestra_core::MaterialExpressionId::from_u128(0xD01B);
    let sample_sum = aestra_core::MaterialExpressionId::from_u128(0xD01C);
    let final_color = aestra_core::MaterialExpressionId::from_u128(0xD01D);
    let particle_opacity = program.outputs.alpha;
    program.expressions.extend([
        MaterialExpression {
            id: particle_color,
            kind: MaterialExpressionKind::Input(SemanticMaterialInput::ParticleColor),
        },
        MaterialExpression {
            id: tint,
            kind: MaterialExpressionKind::Parameter(static_tint_parameter),
        },
        MaterialExpression {
            id: first_product,
            kind: MaterialExpressionKind::Multiply(particle_color, tint),
        },
        MaterialExpression {
            id: second_product,
            kind: MaterialExpressionKind::Multiply(tint, particle_color),
        },
        MaterialExpression {
            id: combined,
            kind: MaterialExpressionKind::Add(first_product, second_product),
        },
        MaterialExpression {
            id: branch_condition,
            kind: MaterialExpressionKind::Parameter(static_branch_parameter),
        },
        MaterialExpression {
            id: effect_time,
            kind: MaterialExpressionKind::Input(SemanticMaterialInput::EffectTime),
        },
        MaterialExpression {
            id: selected_alpha,
            kind: MaterialExpressionKind::Select {
                condition: branch_condition,
                if_false: particle_opacity,
                if_true: effect_time,
            },
        },
        MaterialExpression {
            id: texture,
            kind: MaterialExpressionKind::Parameter(texture_parameter),
        },
        MaterialExpression {
            id: uv,
            kind: MaterialExpressionKind::Input(SemanticMaterialInput::Uv0),
        },
        MaterialExpression {
            id: first_sample,
            kind: MaterialExpressionKind::SampleTexture { texture, uv },
        },
        MaterialExpression {
            id: second_sample,
            kind: MaterialExpressionKind::SampleTexture { texture, uv },
        },
        MaterialExpression {
            id: sample_sum,
            kind: MaterialExpressionKind::Add(first_sample, second_sample),
        },
        MaterialExpression {
            id: final_color,
            kind: MaterialExpressionKind::Multiply(combined, sample_sum),
        },
    ]);
    program.outputs.color = final_color;
    program.outputs.alpha = selected_alpha;
    program
        .save_ron(temporary.path().join("semantic.aestra.material.ron"))
        .unwrap();

    let material = MaterialId::from_u128(0xD004);
    let mut root = EffectAsset::new("Semantic owner", 2.0);
    root.parameters.push(effect_parameter.clone());
    root.material_instances.push(MaterialInstance {
        id: material,
        program: MaterialProgramRef::Project(program.id),
        values: BTreeMap::from([(
            material_parameter,
            MaterialParameterValue::EffectParameter(effect_parameter.id),
        )]),
        render_state: MaterialRenderState::additive_sprite(),
    });
    let mut emitter = Emitter::basic_sprite("Semantic emitter", root.duration);
    emitter.renderers[0].material = material;
    root.emitters.push(emitter);

    let project = EffectCompiler::default()
        .compile_project(&root, &ProjectAssetIndex::scan(temporary.path()))
        .unwrap();

    assert_eq!(project.root.material_programs, [program.normalized()]);
    assert_eq!(project.root.material_instances, root.material_instances);
    assert_eq!(project.root.optimizations.material_common_subexpressions, 2);
    assert_eq!(
        project
            .root
            .optimizations
            .material_specialized_parameter_reads,
        2
    );
    assert_eq!(
        project.root.optimizations.material_pruned_static_branches,
        1
    );
    assert_eq!(project.root.optimizations.material_pruned_features, 2);
    assert_eq!(
        project.root.optimizations.material_texture_samples_authored,
        2
    );
    assert_eq!(
        project
            .root
            .optimizations
            .material_texture_samples_eliminated,
        1
    );
    assert_eq!(project.root.optimizations.material_texture_samples_live, 1);
    assert_eq!(
        project.root.parameter_slots.get(&effect_parameter.id),
        Some(&aestra_runtime::ParameterSlot(0))
    );
    assert_eq!(project.root.emitters[0].renderers[0].material, material);
}

#[test]
fn project_compilation_applies_exposed_clip_parameter_overrides() {
    let temporary = tempfile::tempdir().unwrap();
    let (child, parameter) = parameterized_effect(true);
    child
        .save_ron(temporary.path().join("child.aestra.ron"))
        .unwrap();

    let mut root = EffectAsset::new("Root", 2.0);
    let mut clip = EffectClip::new(child.id, 0.0, 2.0);
    clip.parameter_overrides
        .insert(parameter, Value::Scalar(20.0));
    root.effect_clips.push(clip);

    let project = EffectCompiler::default()
        .compile_project(&root, &ProjectAssetIndex::scan(temporary.path()))
        .unwrap();
    let compiled_override = &project.root.effect_clips[0].parameter_overrides[0];
    assert_eq!(compiled_override.source, parameter);

    let mut samples = Vec::new();
    project.evaluate(0.5, 42, &mut samples);
    assert_eq!(samples.len(), 10);
    assert!(samples.iter().all(|sample| sample.effect == child.id));
}

#[test]
fn project_compilation_diagnoses_orphaned_and_type_changed_clip_overrides() {
    let temporary = tempfile::tempdir().unwrap();
    let (child, parameter) = parameterized_effect(true);
    child
        .save_ron(temporary.path().join("child.aestra.ron"))
        .unwrap();
    let index = ProjectAssetIndex::scan(temporary.path());

    let mut root = EffectAsset::new("Root", 2.0);
    let mut clip = EffectClip::new(child.id, 0.0, 2.0);
    let missing = ParameterId::new();
    clip.parameter_overrides
        .insert(missing, Value::Scalar(10.0));
    root.effect_clips.push(clip);

    let ProjectCompileError::Effect { source, .. } = EffectCompiler::default()
        .compile_project(&root, &index)
        .unwrap_err()
    else {
        panic!("orphaned overrides must be compiler diagnostics");
    };
    assert!(source.report().diagnostics.iter().any(|diagnostic| {
        diagnostic.code == DiagnosticCode::UnknownParameter
            && diagnostic.path.contains(&missing.to_string())
    }));

    root.effect_clips[0].parameter_overrides.clear();
    root.effect_clips[0]
        .parameter_overrides
        .insert(parameter, Value::Vec2([1.0, 2.0]));
    let ProjectCompileError::Effect { source, .. } = EffectCompiler::default()
        .compile_project(&root, &index)
        .unwrap_err()
    else {
        panic!("type-changed overrides must be compiler diagnostics");
    };
    assert!(source.report().diagnostics.iter().any(|diagnostic| {
        diagnostic.code == DiagnosticCode::ParameterTypeMismatch
            && diagnostic.path.contains(&parameter.to_string())
    }));
}

#[test]
fn the_persistent_module_promotes_an_authored_effect_to_stateful_in_production() {
    use aestra_runtime::{SimulationClass, SimulationStateLayout};
    // The built-in Persistent solver is reachable through the STOCK compiler (no test override): it
    // is in the catalog, and adding it to an emitter promotes exactly that emitter to Stateful, names
    // it as the cause, flips the effect's seek mode to restart+replay, and gives the emitter the
    // persistent state layout the GPU backend sizes its state buffer from. This is the authoring →
    // compile half of the stateful backend (hybrid roadmap M6).
    let compiler = EffectCompiler::default();

    // It is a real catalog entry the authoring UI can instantiate to its production defaults.
    let instantiated = compiler
        .registry()
        .instantiate(&ModuleTypeId::new(MODULE_PERSISTENT))
        .expect("the Persistent module is in the built-in catalog");
    assert!(matches!(
        instantiated.parameters,
        ModuleParameters::Persistent {}
    ));

    // One analytic emitter, one made persistent by adding the marker module.
    let mut asset = EffectAsset::new("Debris Field", 2.0);
    asset
        .emitters
        .push(Emitter::basic_sprite("Analytic Sparks", 2.0));
    let mut debris = Emitter::basic_sprite("Persistent Debris", 2.0);
    debris.modules.push(ModuleInstance::persistent());
    asset.emitters.push(debris);

    // The authored effect (marker included) is valid — parameters match the module type and stage.
    asset.validate().expect("the persistent effect is valid");

    // Only the emitter with the marker is promoted, and the marker is named as the cause.
    let classes = compiler.classify_simulation(&asset);
    let sparks = classes
        .iter()
        .find(|c| c.name == "Analytic Sparks")
        .unwrap();
    let debris = classes
        .iter()
        .find(|c| c.name == "Persistent Debris")
        .unwrap();
    assert_eq!(sparks.class, SimulationClass::Analytic);
    assert_eq!(sparks.promoted_by, None);
    assert_eq!(debris.class, SimulationClass::Stateful);
    assert_eq!(
        debris.promoted_by,
        Some(ModuleTypeId::new(MODULE_PERSISTENT)),
        "the Persistent module is identified as the cause of promotion"
    );

    // End to end: the effect compiles, seeks by restart+replay, and carries exactly one stateful
    // emitter (with a persistent state layout) and one analytic emitter (without).
    let compiled = compiler.compile(&asset).unwrap();
    assert_eq!(compiled.seek_mode, SimulationSeekMode::RestartReplay);
    let stateful: Vec<_> = compiled
        .emitters
        .iter()
        .filter(|emitter| emitter.simulation_class == SimulationClass::Stateful)
        .collect();
    let analytic: Vec<_> = compiled
        .emitters
        .iter()
        .filter(|emitter| emitter.simulation_class == SimulationClass::Analytic)
        .collect();
    assert_eq!(stateful.len(), 1, "one emitter is stateful");
    assert_eq!(analytic.len(), 1, "one emitter stays analytic");
    assert!(
        stateful[0]
            .simulation_state_layout()
            .requires_state_buffer()
            && stateful[0].simulation_state_layout().persistent
                == SimulationStateLayout::STATEFUL_PROTOTYPE,
        "the stateful emitter gets the prototype persistent state layout (hybrid M4)"
    );
    assert!(
        !analytic[0]
            .simulation_state_layout()
            .requires_state_buffer(),
        "the analytic emitter allocates no persistent state buffer"
    );

    // The same effect compiled without the marker stays fully analytic and seeks directly.
    let mut analytic_asset = EffectAsset::new("Debris Field", 2.0);
    analytic_asset
        .emitters
        .push(Emitter::basic_sprite("Persistent Debris", 2.0));
    assert_eq!(
        compiler.compile(&analytic_asset).unwrap().seek_mode,
        SimulationSeekMode::StatelessDirect
    );
}

#[test]
fn the_collision_module_promotes_an_emitter_to_stateful_and_carries_its_colliders() {
    use aestra_runtime::SimulationClass;
    // Hybrid roadmap M10 acceptance: adding a Collision module — with no manual "stateful" toggle —
    // promotes exactly its emitter to Stateful (it requires previous-tick state), names itself as the
    // cause, and the compiled emitter carries the authored colliders for the stateful backend to
    // resolve. This is the authoring → compile half of GPU collision.
    let compiler = EffectCompiler::default();

    // It is a real catalog entry the authoring UI can instantiate to a production default (a plane).
    let instantiated = compiler
        .registry()
        .instantiate(&ModuleTypeId::new(MODULE_COLLISION))
        .expect("the Collision module is in the built-in catalog");
    assert!(matches!(
        instantiated.parameters,
        ModuleParameters::Collision { .. }
    ));

    let colliders = vec![
        Collider {
            shape: ColliderShape::Plane {
                normal: [0.0, 1.0, 0.0],
                distance: 0.0,
            },
            restitution: 0.5,
            friction: 0.2,
            kill: false,
        },
        Collider {
            shape: ColliderShape::Sphere {
                center: [0.0, 2.0, 0.0],
                radius: 1.5,
            },
            restitution: 0.8,
            friction: 0.0,
            kill: true,
        },
    ];

    let mut asset = EffectAsset::new("Bouncing Debris", 2.0);
    asset
        .emitters
        .push(Emitter::basic_sprite("Analytic Sparks", 2.0));
    let mut debris = Emitter::basic_sprite("Colliding Debris", 2.0);
    debris
        .modules
        .push(ModuleInstance::collision(colliders.clone()));
    asset.emitters.push(debris);

    asset.validate().expect("the collision effect is valid");

    // Only the emitter with the collision module is promoted, and it is named as the cause.
    let classes = compiler.classify_simulation(&asset);
    let sparks = classes
        .iter()
        .find(|c| c.name == "Analytic Sparks")
        .unwrap();
    let debris_class = classes
        .iter()
        .find(|c| c.name == "Colliding Debris")
        .unwrap();
    assert_eq!(sparks.class, SimulationClass::Analytic);
    assert_eq!(debris_class.class, SimulationClass::Stateful);
    assert_eq!(
        debris_class.promoted_by,
        Some(ModuleTypeId::new(MODULE_COLLISION)),
        "the Collision module is identified as the cause of promotion — no manual stateful toggle"
    );

    // End to end: the stateful emitter carries exactly the authored colliders (order preserved), and
    // collision, like the persistent solver, seeks by restart+replay (backward seek via checkpoint).
    let compiled = compiler.compile(&asset).unwrap();
    assert_eq!(compiled.seek_mode, SimulationSeekMode::RestartReplay);
    let stateful: Vec<_> = compiled
        .emitters
        .iter()
        .filter(|emitter| emitter.simulation_class == SimulationClass::Stateful)
        .collect();
    assert_eq!(stateful.len(), 1, "one emitter is stateful");
    assert_eq!(
        stateful[0].colliders, colliders,
        "the compiled stateful emitter carries the authored colliders in order"
    );
    assert!(
        compiled
            .emitters
            .iter()
            .filter(|emitter| emitter.simulation_class == SimulationClass::Analytic)
            .all(|emitter| emitter.colliders.is_empty()),
        "the analytic emitter carries no colliders"
    );

    // M11: the compiled effect derives its collision input requirement — authored colliders, which are
    // time-addressable — and, being reconstructible, advertises exact backward seek. The authored-only
    // GPU backend can supply the requirement, so it resolves without error.
    use aestra_core::{
        CollisionBackendCapabilities, CollisionInputAvailability, CollisionInputSource,
    };
    let inputs = compiled.collision_inputs();
    assert_eq!(inputs.sources(), &[CollisionInputSource::AuthoredColliders]);
    assert_eq!(
        inputs.availability(),
        Some(CollisionInputAvailability::TimeAddressable)
    );
    assert!(
        compiled.supports_exact_backward_seek(),
        "authored colliders are time-addressable, so exact backward seek is advertised"
    );
    assert!(
        inputs
            .resolve_against(&CollisionBackendCapabilities::authored_only())
            .is_ok(),
        "the authored-only backend supplies authored colliders"
    );

    // A fully analytic effect requires no collision inputs and is trivially exactly seekable.
    let mut analytic_asset = EffectAsset::new("Just Sparks", 2.0);
    analytic_asset
        .emitters
        .push(Emitter::basic_sprite("Sparks", 2.0));
    let analytic_compiled = compiler.compile(&analytic_asset).unwrap();
    assert!(analytic_compiled.collision_inputs().is_empty());
    assert!(analytic_compiled.supports_exact_backward_seek());
}

#[test]
fn builtin_module_inputs_express_losslessly_as_property_schemas() {
    use aestra_compiler::BUILTIN_PROPERTY_SCHEMA_VERSION;
    // Extensibility redesign M2 (§19.1): PropertySchema is the generalization of ModuleMetadata.inputs.
    // Every built-in module's inputs must express as a schema with one descriptor per input, preserving
    // identity/type/default/unit — so built-ins and plugins share one control-rendering and validation
    // path — and each built-in's default payload must validate cleanly against its own schema.
    let registry = ModuleRegistry::builtin();
    let mut modules_with_inputs = 0;
    for metadata in registry.iter() {
        let schema = metadata.property_schema();
        assert_eq!(schema.schema_version, BUILTIN_PROPERTY_SCHEMA_VERSION);
        assert_eq!(
            schema.properties.len(),
            metadata.inputs.len(),
            "{} expresses one descriptor per input",
            metadata.type_id.0
        );
        for input in &metadata.inputs {
            let descriptor = schema.descriptor(input.name).unwrap_or_else(|| {
                panic!("{} has a descriptor for {}", metadata.type_id.0, input.name)
            });
            assert_eq!(descriptor.label, input.display_name);
            assert_eq!(descriptor.value_type, input.value_type);
            assert_eq!(&descriptor.default, &input.default_value);
            assert_eq!(descriptor.unit.as_deref(), input.unit);
        }
        if !metadata.inputs.is_empty() {
            modules_with_inputs += 1;
        }
        // The built-in's own defaults must be valid under the schema-driven validator.
        let defaults = schema.default_bag();
        assert!(
            schema.validate(&defaults).is_empty(),
            "{}'s default payload validates against its schema",
            metadata.type_id.0
        );
        assert!(
            schema.unknown_keys(&defaults).is_empty(),
            "{}'s default payload has no undescribed keys",
            metadata.type_id.0
        );
    }
    assert!(
        modules_with_inputs >= 3,
        "several built-ins carry authored inputs expressed as schemas"
    );
}

#[test]
fn a_third_party_stage_hosts_standard_modules_by_capability() {
    use aestra_compiler::{CapabilitySet, LifecycleRole, ModuleMultiplicity, StageTypeDescriptor};
    use aestra_core::{
        CAPABILITY_HOSTS_PARTICLE_UPDATE, CapabilityId, MODULE_APPEARANCE, MODULE_PERSISTENT,
        StageTypeId,
    };
    // Extensible-stages M4 acceptance: a third-party stage that merely *provides* the particle-update
    // capability hosts the standard particle-update modules — with no hardcoded knowledge of its type
    // id on either side. Compatibility is capability satisfaction, not a concrete stage-type check.
    let registry = ModuleRegistry::builtin();
    let third_party = StageTypeDescriptor {
        type_id: StageTypeId::new("org.example.plugin::stage/custom_update"),
        display_name: "Custom Update".to_string(),
        role: None,
        provides: CapabilitySet::new([CapabilityId::new(CAPABILITY_HOSTS_PARTICLE_UPDATE)]),
        backend: Default::default(),
    };

    let motion = registry.get(&ModuleTypeId::new(MODULE_MOTION)).unwrap();
    let appearance = registry.get(&ModuleTypeId::new(MODULE_APPEARANCE)).unwrap();
    let shape = registry.get(&ModuleTypeId::new(MODULE_SHAPE)).unwrap();
    assert!(
        third_party.hosts(&motion.required_capabilities()),
        "the third-party stage hosts a standard particle-update module by capability"
    );
    assert!(third_party.hosts(&appearance.required_capabilities()));
    assert!(
        !third_party.hosts(&shape.required_capabilities()),
        "a particle-spawn module is not hosted by a particle-update stage"
    );

    // The built-in lifecycle descriptor gives the same answers the old concrete stage check did.
    let builtin = StageTypeDescriptor::lifecycle(LifecycleRole::ParticleUpdate);
    assert!(builtin.hosts(&motion.required_capabilities()));
    assert!(!builtin.hosts(&shape.required_capabilities()));

    // The persistent solver is a singleton (M4 multiplicity).
    let persistent = registry.get(&ModuleTypeId::new(MODULE_PERSISTENT)).unwrap();
    assert_eq!(persistent.multiplicity, ModuleMultiplicity::Single);
}

#[test]
fn a_plugin_renderer_registers_compiles_and_produces_an_extension_plan() {
    use aestra_compiler::{ExtensionRegistry, RendererDescriptor};
    use aestra_core::{
        DEFAULT_SPRITE_MATERIAL_ID, PropertySchema, RendererId, RendererInstance,
        RendererProperties, RendererTypeId,
    };
    // Extensible-stages M8: a registered plugin renderer appears in the catalog, compiles, and produces
    // a validated generic extension renderer plan — with no core RendererPlanKind variant and no format
    // bump. `material` stays structural.
    let mut registry = ExtensionRegistry::builtin();
    let glow = RendererTypeId::new("org.example.plugin::renderer/glow");
    registry
        .register_renderer(RendererDescriptor::extension(
            glow.clone(),
            "Glow",
            PropertySchema::new(1, Vec::new()),
        ))
        .expect("plugin renderer registers");
    assert!(
        registry.renderers.get(&glow).is_some(),
        "the plugin renderer appears in the catalog for authoring"
    );
    let compiler = EffectCompiler::with_extensions(registry);

    let mut asset = EffectAsset::new("Glowing", 2.0);
    let mut emitter = Emitter::basic_sprite("Emitter", 2.0);
    let mut payload = std::collections::BTreeMap::new();
    payload.insert("intensity".to_string(), Value::Scalar(2.0));
    emitter.renderers = vec![RendererInstance {
        id: RendererId::new(),
        renderer_type: glow.clone(),
        enabled: true,
        material: DEFAULT_SPRITE_MATERIAL_ID,
        properties: RendererProperties::Custom(payload),
        label: None,
        schema_version: None,
    }];
    asset.emitters.push(emitter);

    let compiled = compiler
        .compile(&asset)
        .expect("the plugin-renderer effect compiles");
    let compiled_emitter = &compiled.emitters[0];
    assert!(
        compiled_emitter.renderers.is_empty(),
        "the plugin renderer does not produce a typed built-in plan"
    );
    assert_eq!(compiled_emitter.extension_renderers.len(), 1);
    let extension = &compiled_emitter.extension_renderers[0];
    assert_eq!(extension.renderer_type, glow);
    assert_eq!(
        extension.material, DEFAULT_SPRITE_MATERIAL_ID,
        "material stays structural, not folded into the payload"
    );
    assert_eq!(extension.payload.get_f32("intensity"), Some(2.0));

    // Without the plugin registered, the same effect is rejected (unsupported renderer).
    assert!(
        EffectCompiler::default().compile(&asset).is_err(),
        "an unregistered plugin renderer is rejected"
    );
}

#[test]
fn compiled_emitter_carries_a_stage_id_based_generic_stage_plan() {
    // Extensible-stages M5: the compiler produces a generic, stage-identified plan alongside the legacy
    // three-vector execution plan. It holds the same instructions (CPU behavior unchanged), gives every
    // stage a stable id + stage-type, supports stage-id source navigation, and is deterministic.
    let compiler = EffectCompiler::default();
    let mut asset = EffectAsset::new("Stages", 2.0);
    asset.emitters.push(Emitter::basic_sprite("Emitter", 2.0));
    let compiled = compiler.compile(&asset).unwrap();
    let emitter = &compiled.emitters[0];

    // The generic plan rebuilds the exact legacy execution plan (bit/order equivalent).
    assert_eq!(emitter.stages.to_execution_plan(), emitter.execution);
    assert!(!emitter.stages.is_empty());

    // Canonical lifecycle order with stable, distinct stage ids and stage-type identities.
    let types: Vec<&str> = emitter
        .stages
        .stages
        .iter()
        .map(|stage| stage.stage_type.as_str())
        .collect();
    assert_eq!(
        types,
        vec![
            aestra_core::AESTRA_STAGE_EMITTER_UPDATE,
            aestra_core::AESTRA_STAGE_PARTICLE_SPAWN,
            aestra_core::AESTRA_STAGE_PARTICLE_UPDATE,
        ]
    );
    let ids: std::collections::BTreeSet<_> =
        emitter.stages.stages.iter().map(|stage| stage.id).collect();
    assert_eq!(
        ids.len(),
        emitter.stages.stages.len(),
        "stage ids are distinct"
    );

    // Stage-id source navigation: a module resolves to the stage that runs it.
    let motion_source = emitter.execution.particle_update[0].source();
    let stage = emitter
        .stages
        .stage_of_module(motion_source)
        .expect("the module resolves to a stage");
    assert_eq!(
        stage.stage_type.as_str(),
        aestra_core::AESTRA_STAGE_PARTICLE_UPDATE
    );

    // Deterministic: recompiling the same asset yields the same stage ids.
    let again = compiler.compile(&asset).unwrap();
    assert_eq!(
        emitter.stages.stages[0].id,
        again.emitters[0].stages.stages[0].id
    );
}

#[test]
fn duplicate_singleton_modules_in_one_stage_are_rejected() {
    // A Single-multiplicity module (the persistent solver) may appear at most once per stage.
    use aestra_core::ModuleInstance;
    let compiler = EffectCompiler::default();
    let mut asset = EffectAsset::new("Double Solver", 2.0);
    let mut emitter = Emitter::basic_sprite("Emitter", 2.0);
    emitter.modules.push(ModuleInstance::persistent());
    emitter.modules.push(ModuleInstance::persistent());
    asset.emitters.push(emitter);

    let report = compiler.compile(&asset).unwrap_err();
    assert!(
        report.to_string().to_lowercase().contains("singleton"),
        "two persistent solvers on one emitter are rejected as a singleton violation: {report}"
    );

    // One solver is fine.
    let mut ok = EffectAsset::new("Single Solver", 2.0);
    let mut emitter = Emitter::basic_sprite("Emitter", 2.0);
    emitter.modules.push(ModuleInstance::persistent());
    ok.emitters.push(emitter);
    assert!(
        compiler.compile(&ok).is_ok(),
        "one persistent solver is valid"
    );
}

#[test]
fn a_homing_target_bound_to_a_host_object_resolves_into_effect_space_and_can_be_lost() {
    use aestra_core::{
        AESTRA_FIELD_LINEAR_VELOCITY, AESTRA_FIELD_POSITION, BindingFieldId, BindingUpdateMode,
        EffectBinding, HostFieldRef, ModuleInstance, PropertySource,
    };
    use aestra_runtime::{EffectInstance, HomingTarget, SpatialBindingSnapshot};
    let mut effect = EffectAsset::new("Homing", 4.0);
    let mut target = EffectBinding::spatial("Target", BindingUpdateMode::Live);
    target
        .optional_fields
        .insert(BindingFieldId::new(AESTRA_FIELD_LINEAR_VELOCITY));
    let mut emitter = aestra_core::Emitter::basic_sprite("Sparks", 4.0);
    let mut homing = ModuleInstance::homing([1.0, 2.0, 3.0], 30.0);
    for (input, field) in [
        ("target", AESTRA_FIELD_POSITION),
        ("target_velocity", AESTRA_FIELD_LINEAR_VELOCITY),
    ] {
        homing
            .property_sources
            .insert(input.into(), PropertySource::HostBinding);
        homing
            .host_bindings
            .insert(input.into(), HostFieldRef::new(target.id, field));
    }
    emitter.modules.push(homing);
    effect.emitters.push(emitter);
    effect.bindings.push(target);
    let compiled = EffectCompiler::default().compile(&effect).unwrap();
    let emitter = &compiled.emitters[0];
    assert_eq!(
        emitter.simulation_class,
        aestra_runtime::SimulationClass::Stateful,
        "homing promotes the emitter"
    );
    let homing = emitter.homing.clone().expect("the homing module compiled");
    assert!(homing.target_source.is_some() && homing.velocity_source.is_some());
    assert_eq!(homing.config.speed, 30.0);

    // The effect placed 10 along +x: world (15, 0, 0) is effect (5, 0, 0); a velocity only rotates.
    let world_to_effect = [
        [1.0, 0.0, 0.0, -10.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
    ];
    let mut instance = EffectInstance::new(std::sync::Arc::new(compiled));
    assert_eq!(
        homing.resolve(&instance, world_to_effect),
        None,
        "unbound: the target is lost"
    );
    let layout = instance.effect().bindings[0].layout.clone();
    let mut snapshot = SpatialBindingSnapshot::at([15.0, 0.0, 0.0]);
    snapshot.linear_velocity = Some([0.0, 4.0, 0.0]);
    instance
        .set_binding(
            aestra_runtime::BindingSlot(0),
            Some(snapshot.to_snapshot(&layout)),
        )
        .unwrap();
    assert_eq!(
        homing.resolve(&instance, world_to_effect),
        Some(HomingTarget {
            position: [5.0, 0.0, 0.0],
            velocity: [0.0, 4.0, 0.0],
        })
    );
    // Not bound at all, the input is the authored point, as is.
    let mut fixed = homing.clone();
    fixed.target_source = None;
    fixed.velocity_source = None;
    assert_eq!(
        fixed.resolve(&instance, world_to_effect),
        Some(HomingTarget {
            position: [1.0, 2.0, 3.0],
            velocity: [0.0; 3],
        })
    );
    // Losses under each policy.
    let mut tracker = aestra_runtime::HomingTracker::default();
    let seen = HomingTarget {
        position: [5.0, 0.0, 0.0],
        velocity: [0.0, 4.0, 0.0],
    };
    use aestra_runtime::HomingLostPolicy::*;
    assert_eq!(tracker.resolve(KeepLastPosition, None), None, "never seen");
    assert_eq!(tracker.resolve(KeepLastPosition, Some(seen)), Some(seen));
    assert_eq!(
        tracker.resolve(KeepLastPosition, None),
        Some(HomingTarget {
            position: seen.position,
            velocity: [0.0; 3],
        }),
        "where it was, standing still"
    );
    assert_eq!(tracker.resolve(KeepDirection, None), None);
    assert_eq!(tracker.resolve(Kill, None), None);
}

#[test]
fn an_attached_emitter_follows_its_bound_object_into_effect_space() {
    use aestra_core::{
        AESTRA_FIELD_ROTATION, AttachmentInherit, BindingFieldId, BindingUpdateMode, EffectBinding,
        EmitterAttachment,
    };
    use aestra_runtime::{BindingSlot, EffectInstance, SpatialBindingSnapshot};
    let mut effect = EffectAsset::new("Attached", 4.0);
    let mut blade = EffectBinding::spatial("Blade", BindingUpdateMode::Live);
    let mut emitter = aestra_core::Emitter::basic_sprite("Wake", 4.0);
    emitter.transform.translation = [1.0, 0.0, 0.0];
    emitter.attachment = Some(EmitterAttachment {
        binding: blade.id,
        inherit: AttachmentInherit::PositionAndRotation,
    });
    effect.emitters.push(emitter);
    effect.bindings.push(blade.clone());

    // Inheriting rotation needs the binding to declare it.
    let report = EffectCompiler::default().compile(&effect).unwrap_err();
    assert!(
        report.to_string().contains(AESTRA_FIELD_ROTATION),
        "the missing rotation field is named: {report}"
    );
    blade
        .optional_fields
        .insert(BindingFieldId::new(AESTRA_FIELD_ROTATION));
    effect.bindings[0] = blade.clone();
    // An undeclared binding is rejected.
    let mut stray = effect.clone();
    stray.emitters[0].attachment.as_mut().unwrap().binding = aestra_core::BindingId::new();
    let report = EffectCompiler::default().compile(&stray).unwrap_err();
    assert!(
        report.to_string().contains("is not declared"),
        "the stray binding is reported: {report}"
    );

    let compiled = EffectCompiler::default().compile(&effect).unwrap();
    let emitter = &compiled.emitters[0];
    assert_eq!(
        emitter.simulation_class,
        aestra_runtime::SimulationClass::Stateful,
        "an attachment promotes the emitter: its spawns must remember where the object was"
    );
    let attachment = emitter.attachment.clone().expect("the attachment compiled");
    assert!(attachment.rotation.is_some());
    let authored = emitter.transform;

    // The effect placed 10 along +x and scaled 2: world (14, 0, 0) is effect (2, 0, 0).
    let world_to_effect = [
        [0.5, 0.0, 0.0, -5.0],
        [0.0, 0.5, 0.0, 0.0],
        [0.0, 0.0, 0.5, 0.0],
    ];
    let mut instance = EffectInstance::new(std::sync::Arc::new(compiled));
    assert_eq!(
        attachment.resolve(&instance, world_to_effect, authored),
        None,
        "unbound: the caller keeps the last placement"
    );
    let layout = instance.effect().bindings[0].layout.clone();
    // The blade turned a quarter about +y: the authored +x offset becomes -z.
    let half = std::f32::consts::FRAC_1_SQRT_2;
    let mut snapshot = SpatialBindingSnapshot::at([14.0, 0.0, 0.0]);
    snapshot.rotation = [0.0, half, 0.0, half];
    instance
        .set_binding(BindingSlot(0), Some(snapshot.to_snapshot(&layout)))
        .unwrap();
    let placed = attachment
        .resolve(&instance, world_to_effect, authored)
        .unwrap();
    let near = |a: [f32; 3], b: [f32; 3]| a.iter().zip(b).all(|(a, b)| (a - b).abs() < 1e-5);
    assert!(near(placed.translation, [2.0, 0.0, -1.0]), "{placed:?}");
    let rotation = placed.rotation;
    assert!(
        near([rotation[0], rotation[1], rotation[2]], [0.0, half, 0.0])
            && (rotation[3] - half).abs() < 1e-5,
        "{placed:?}"
    );
    assert_eq!(placed.scale, authored.scale);

    // Position only: the offset stays unrotated and the authored rotation is kept.
    let mut position_only = attachment.clone();
    position_only.rotation = None;
    let placed = position_only
        .resolve(&instance, world_to_effect, authored)
        .unwrap();
    assert!(near(placed.translation, [3.0, 0.0, 0.0]), "{placed:?}");
    assert_eq!(placed.rotation, authored.rotation);
}

#[test]
fn particle_output_routes_compile_to_event_reporting_sources() {
    use aestra_core::{EventAggregation, EventDefinition, EventTrigger, ParticleOutputRoute};
    let mut effect = EffectAsset::new("Fireworks", 4.0);
    let rockets = aestra_core::Emitter::basic_sprite("Rockets", 4.0);
    let smoke = aestra_core::Emitter::basic_sprite("Smoke", 4.0);
    let exploded = EventDefinition::new("Exploded");
    let mut route = ParticleOutputRoute::new(rockets.id, EventTrigger::OnDeath, exploded.id);
    route.aggregation = EventAggregation::EachEvent { limit: 4 };
    effect.emitters = vec![rockets, smoke];
    effect.event_outputs = vec![exploded];
    effect.particle_outputs = vec![route];

    let compiled = EffectCompiler::default().compile(&effect).unwrap();
    assert_eq!(
        compiled.event_routes,
        [aestra_runtime::CompiledEventRoute::ParticleOutput(
            aestra_runtime::CompiledParticleOutput {
                output: "Exploded".into(),
                source: 0,
                trigger: EventTrigger::OnDeath,
                aggregation: EventAggregation::EachEvent { limit: 4 },
            }
        )]
    );
    // The source reports its deaths from persistent particles, and still emits on its own.
    assert_eq!(
        compiled.emitters[0].simulation_class,
        aestra_runtime::SimulationClass::Stateful
    );
    assert_eq!(
        compiled.event_mask(0),
        aestra_runtime::event_trigger_bit(EventTrigger::OnDeath)
    );
    assert!(!compiled.is_event_target(0));
    assert_eq!(
        compiled.emitters[1].simulation_class,
        aestra_runtime::SimulationClass::Analytic
    );
    // A route from a disabled emitter is dropped: its output is never raised.
    let mut disabled = effect.clone();
    disabled.emitters[0].enabled = false;
    assert!(
        EffectCompiler::default()
            .compile(&disabled)
            .unwrap()
            .event_routes
            .is_empty()
    );
}

#[test]
fn event_links_compile_to_stateful_emitters_and_sub_emitters() {
    use aestra_core::{EventLink, EventTrigger};
    let mut effect = EffectAsset::new("Fireworks", 4.0);
    let rockets = aestra_core::Emitter::basic_sprite("Rockets", 4.0);
    let burst = aestra_core::Emitter::basic_sprite("Burst", 4.0);
    let mut link = EventLink::new(rockets.id, EventTrigger::OnDeath, burst.id);
    link.count = 48;
    link.inherit_velocity = 0.25;
    effect.emitters = vec![rockets, burst];
    effect.events.push(link.clone());
    assert!(
        effect
            .validation_report()
            .diagnostics
            .iter()
            .all(|diagnostic| diagnostic.code != aestra_core::DiagnosticCode::UnsupportedEventLink),
        "event links run (host bindings HB9b)"
    );

    let compiled = EffectCompiler::default().compile(&effect).unwrap();
    assert!(
        compiled
            .emitters
            .iter()
            .all(|emitter| emitter.simulation_class == aestra_runtime::SimulationClass::Stateful),
        "both ends of a link simulate persistent particles"
    );
    assert_eq!(
        compiled.event_links,
        [aestra_runtime::CompiledEventLink {
            source: 0,
            trigger: EventTrigger::OnDeath,
            target: 1,
            count: 48,
            inherit: 0.25,
        }]
    );
    assert!(compiled.is_event_target(1) && !compiled.is_event_target(0));
    assert_eq!(
        compiled.event_mask(0),
        aestra_runtime::event_trigger_bit(EventTrigger::OnDeath)
    );
    assert_eq!(compiled.event_mask(1), 0);

    // A count out of range is rejected.
    let mut bad = effect.clone();
    bad.events[0].count = 0;
    assert!(EffectCompiler::default().compile(&bad).is_err());
    // A link from a disabled emitter is dropped: it raises nothing.
    let mut disabled = effect.clone();
    disabled.emitters[0].enabled = false;
    assert!(
        EffectCompiler::default()
            .compile(&disabled)
            .unwrap()
            .event_links
            .is_empty()
    );
    // Older assets without the new fields read their defaults.
    let path = std::env::temp_dir().join(format!(
        "aestra-event-links-{}.aestra.ron",
        std::process::id()
    ));
    effect.save_ron(&path).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    let old = text
        .replace("count:48,", "")
        .replace("count: 48,", "")
        .replace("inherit_velocity:0.25,", "")
        .replace("inherit_velocity: 0.25,", "");
    assert_ne!(old, text, "the fields were written");
    let reloaded = EffectAsset::from_ron(&old).unwrap();
    assert_eq!(
        (
            reloaded.events[0].count,
            reloaded.events[0].inherit_velocity
        ),
        (1, 0.0)
    );
}

#[test]
fn a_recorded_binding_trace_drives_the_instance_and_makes_live_input_replayable() {
    use aestra_core::{
        AESTRA_FIELD_LINEAR_VELOCITY, AESTRA_FIELD_POSITION, BindingFieldId, BindingUpdateMode,
        EffectBinding, HostFieldRef, HostInputAvailability, ModuleInstance, PropertySource,
    };
    use aestra_runtime::{
        BindingFrame, BindingRecorder, BindingSlot, BindingTrace, EffectInstance,
        SpatialBindingSnapshot, StatefulSimulation,
    };
    let mut effect = EffectAsset::new("Homing", 4.0);
    let mut target = EffectBinding::spatial("Target", BindingUpdateMode::Live);
    target
        .optional_fields
        .insert(BindingFieldId::new(AESTRA_FIELD_LINEAR_VELOCITY));
    let mut emitter = aestra_core::Emitter::basic_sprite("Sparks", 4.0);
    let mut homing = ModuleInstance::homing([0.0; 3], 20.0);
    homing
        .property_sources
        .insert("target".into(), PropertySource::HostBinding);
    homing.host_bindings.insert(
        "target".into(),
        HostFieldRef::new(target.id, AESTRA_FIELD_POSITION),
    );
    emitter.modules.push(homing);
    effect.emitters.push(emitter);
    effect.bindings.push(target);
    let compiled = std::sync::Arc::new(EffectCompiler::default().compile(&effect).unwrap());
    let mut instance = EffectInstance::new(compiled.clone());
    assert_eq!(
        instance.host_input_availability(),
        HostInputAvailability::ForwardOnly,
        "a live homing target nobody records cannot be replayed exactly"
    );
    assert!(!instance.supports_exact_backward_seek());

    // A mock target circling the origin drives the instance.
    let trace = std::sync::Arc::new(
        BindingTrace::circle(&compiled, BindingSlot(0), [0.0, 2.0, 0.0], 5.0, 1.5, 240).unwrap(),
    );
    instance.set_binding_trace(Some(trace.clone()));
    assert_eq!(
        instance.host_input_availability(),
        HostInputAvailability::Recordable
    );
    assert!(instance.supports_exact_backward_seek());
    let epoch = instance.host_input_epoch();
    assert_eq!(epoch, trace.identity());
    let position = |instance: &EffectInstance| {
        instance
            .binding_field(BindingSlot(0), &BindingFieldId::new(AESTRA_FIELD_POSITION))
            .map(<[f32]>::to_vec)
    };
    let at_tick = |tick: u64| {
        let layout = &compiled.bindings[0].layout;
        trace.frame(tick).unwrap().snapshots[0]
            .as_ref()
            .unwrap()
            .field(layout, &BindingFieldId::new(AESTRA_FIELD_POSITION))
            .map(<[f32]>::to_vec)
    };
    let tick = aestra_runtime::trace_tick;
    instance.seek(2.0);
    assert_eq!(position(&instance), at_tick(tick(2.0)));
    instance.seek(0.5);
    assert_eq!(
        position(&instance),
        at_tick(tick(0.5)),
        "a backward seek reads the past input"
    );
    instance.advance(0.25);
    assert_eq!(position(&instance), at_tick(tick(instance.time())));
    assert!((40..=46).contains(&tick(instance.time())));
    assert_eq!(
        instance.host_input_epoch(),
        epoch,
        "seeking keeps the trace's identity"
    );
    // The host cannot override a trace.
    instance
        .set_spatial_binding("Target", SpatialBindingSnapshot::at([99.0, 0.0, 0.0]))
        .unwrap();
    assert_eq!(position(&instance), at_tick(tick(instance.time())));
    // Past its end, the last frame holds.
    instance.seek(3.99);
    assert_eq!(position(&instance), at_tick(239));

    // The schedule a stateful backend replays with: tick by tick, the trace's target.
    let homing = compiled.emitters[0].homing.clone().unwrap();
    let identity = aestra_runtime::IDENTITY_AFFINE;
    let schedule = homing.schedule(&compiled, &trace, 240, identity);
    assert_eq!(schedule.len(), 240);
    for tick in [0, 17, 100, 239] {
        assert_eq!(
            schedule[tick as usize].map(|target| target.position.to_vec()),
            at_tick(tick)
        );
    }
    // Replaying from a checkpoint under the schedule reproduces the uninterrupted run exactly.
    let config = aestra_runtime::StatefulConfig {
        gravity: [0.0; 3],
        spawn_per_tick: 2,
        speed: (4.0, 6.0),
        lifetime: (2.0, 3.0),
        direction: [0.0, 1.0, 0.0],
        spread: 0.8,
        velocity_distribution: aestra_core::VelocityDistribution::LegacyCone,
        drag: 0.0,
        shape: aestra_runtime::SpawnShape::Point,
        turbulence: 0.0,
        placement: aestra_runtime::SpawnPlacement::IDENTITY,
        colliders: [aestra_core::Collider::NONE; aestra_runtime::MAX_COLLIDERS],
        collider_count: 0,
        capacity: 512,
        homing: Some(homing.config),
    };
    let run = |from: StatefulSimulation, until: usize| {
        let mut simulation = from;
        while (simulation.tick() as usize) < until {
            simulation.set_homing_target(schedule[simulation.tick() as usize]);
            simulation.advance_tick();
        }
        simulation
    };
    let checkpoint = run(StatefulSimulation::new(config, 11), 90);
    let straight = run(checkpoint.clone(), 200);
    let replayed = run(run(checkpoint, 150).clone(), 200);
    assert_eq!(straight.alive_particles(), replayed.alive_particles());

    // Returning the bindings to the host: live again, nothing bound until it pushes.
    instance.set_binding_trace(None);
    assert_eq!(position(&instance), None);
    assert_eq!(
        instance.host_input_availability(),
        HostInputAvailability::ForwardOnly
    );

    // Recording: a skipped tick repeats the previous frame; recording earlier truncates.
    let frame = |x: f32| BindingFrame {
        snapshots: vec![Some(
            SpatialBindingSnapshot::at([x, 0.0, 0.0]).to_snapshot(&compiled.bindings[0].layout),
        )],
    };
    let mut recorder = BindingRecorder::new();
    recorder.record(0, &frame(0.0));
    recorder.record(1, &frame(1.0));
    recorder.record(3, &frame(3.0));
    assert_eq!(recorder.len(), 4);
    let recorded = recorder.trace();
    assert_eq!(recorded.frame(2), Some(&frame(1.0)), "a skipped tick holds");
    recorder.record(2, &frame(-2.0));
    assert_eq!(recorder.len(), 3, "a seek back drops the later history");
    assert_ne!(recorder.trace().identity(), recorded.identity());
    assert_eq!(
        BindingTrace::new(vec![frame(0.0), frame(1.0)]).identity(),
        BindingTrace::new(vec![frame(0.0), frame(1.0)]).identity(),
        "the same content, the same identity"
    );
}

#[test]
fn a_world_collider_requires_the_hosts_world_sdf() {
    use aestra_core::{
        Collider, ColliderShape, CollisionBackendCapabilities, CollisionInputSource, ModuleInstance,
    };
    let mut effect = EffectAsset::new("World Bounce", 2.0);
    let mut emitter = aestra_core::Emitter::basic_sprite("Sparks", 2.0);
    emitter.modules.push(ModuleInstance::collision(vec![
        Collider {
            shape: ColliderShape::World { radius: 0.25 },
            restitution: 0.5,
            friction: 0.2,
            kill: false,
        },
        Collider {
            shape: ColliderShape::Plane {
                normal: [0.0, 1.0, 0.0],
                distance: -50.0,
            },
            restitution: 0.0,
            friction: 0.0,
            kill: true,
        },
    ]));
    effect.emitters.push(emitter);
    let compiled = EffectCompiler::default().compile(&effect).unwrap();
    let inputs = compiled.collision_inputs();
    assert_eq!(
        inputs.sources(),
        [
            CollisionInputSource::AuthoredColliders,
            CollisionInputSource::SignedDistanceField
        ]
    );
    assert!(inputs.supports_exact_backward_seek());
    assert!(
        inputs
            .resolve_against(&CollisionBackendCapabilities::authored_only())
            .is_err(),
        "a backend without a world SDF refuses it explicitly"
    );
    assert!(
        inputs
            .resolve_against(&CollisionBackendCapabilities::new([
                CollisionInputSource::AuthoredColliders,
                CollisionInputSource::SignedDistanceField,
            ]))
            .is_ok()
    );
    // A negative radius is invalid.
    let mut bad = effect.clone();
    if let aestra_core::ModuleParameters::Collision { colliders } =
        &mut bad.emitters[0].modules.last_mut().unwrap().parameters
    {
        colliders[0].shape = ColliderShape::World { radius: -1.0 };
    }
    assert!(EffectCompiler::default().compile(&bad).is_err());
}

#[test]
fn a_physics_collider_requires_the_hosts_physics_scene_and_is_forward_only() {
    use aestra_core::{Collider, ColliderShape, CollisionInputSource, ModuleInstance};
    let mut effect = EffectAsset::new("Physics Bounce", 2.0);
    let mut emitter = aestra_core::Emitter::basic_sprite("Sparks", 2.0);
    emitter
        .modules
        .push(ModuleInstance::collision(vec![Collider {
            shape: ColliderShape::Physics { radius: 0.2 },
            restitution: 0.5,
            friction: 0.2,
            kill: false,
        }]));
    effect.emitters.push(emitter);
    let compiled = EffectCompiler::default().compile(&effect).unwrap();
    let inputs = compiled.collision_inputs();
    assert_eq!(inputs.sources(), [CollisionInputSource::EnginePhysicsQuery]);
    assert!(
        !inputs.supports_exact_backward_seek(),
        "the host's bodies move under its own simulation: seeking back is not exact"
    );
    assert_eq!(
        compiled.emitters[0].simulation_class,
        aestra_runtime::SimulationClass::Stateful
    );
}

#[test]
fn the_public_interface_lists_what_a_game_sets_binds_hears_and_supplies() {
    use aestra_core::{
        AESTRA_FIELD_LINEAR_VELOCITY, AESTRA_FIELD_POSITION, BindingFieldId, BindingUpdateMode,
        Collider, ColliderShape, EffectBinding, HostFieldRef, HostInputAvailability,
        ModuleInstance, PropertySource,
    };
    let mut effect = EffectAsset::new("Homing Bolt", 2.0);
    effect.playback_mode = aestra_core::EffectPlaybackMode::Once;
    // Parameters the effect reads: the compiled interface lists no unused one.
    let power = EffectParameter {
        id: ParameterId::new(),
        name: "Power".into(),
        default: Value::Scalar(1.0),
        exposed: true,
    };
    let MaterialProperties::Sprite { softness, .. } = &mut effect.materials[0].properties;
    *softness = MaterialInput::Parameter(power.id);
    effect.parameters.push(power);
    let mut target = EffectBinding::spatial("Target", BindingUpdateMode::Live);
    target
        .optional_fields
        .insert(BindingFieldId::new(AESTRA_FIELD_LINEAR_VELOCITY));
    let source = EffectBinding::spatial("Source", BindingUpdateMode::SnapshotOnSpawn);
    let mut emitter = Emitter::basic_sprite("Sparks", 2.0);
    let mut homing = ModuleInstance::homing([0.0; 3], 30.0);
    homing
        .property_sources
        .insert("target".into(), PropertySource::HostBinding);
    homing.host_bindings.insert(
        "target".into(),
        HostFieldRef::new(target.id, AESTRA_FIELD_POSITION),
    );
    emitter.modules.push(homing);
    emitter
        .modules
        .push(ModuleInstance::collision(vec![Collider {
            shape: ColliderShape::Physics { radius: 0.2 },
            restitution: 0.5,
            friction: 0.2,
            kill: false,
        }]));
    effect.emitters.push(emitter);
    effect.bindings = vec![target, source];
    // Timeline cues reach the host as well (event system E0.5).
    effect.choreography_events = vec![
        aestra_core::ChoreographyEvent::new(
            "Launch",
            0.5,
            aestra_core::ChoreographyEventPayload::GameplayNotify {
                topic: "whoosh".into(),
            },
        ),
        aestra_core::ChoreographyEvent::new(
            "Boom",
            1.0,
            aestra_core::ChoreographyEventPayload::PlaySound { cue: "boom".into() },
        ),
    ];
    // Declared events (event system E1).
    effect.event_inputs = vec![aestra_core::EventDefinition::new("Detonate").with_field(
        aestra_core::EventField::new("position", aestra_core::EventFieldType::Vec3),
    )];
    effect.event_outputs = vec![aestra_core::EventDefinition::new("Exploded")];
    let interface = EffectCompiler::default()
        .compile(&effect)
        .unwrap()
        .interface();

    assert_eq!(interface.parameters.len(), 1);
    assert_eq!(interface.parameters[0].name, "Power");
    assert_eq!(
        interface.parameters[0].value_type,
        aestra_core::ValueType::Scalar
    );

    let target = &interface.bindings[0];
    assert_eq!(
        (target.name.as_str(), target.kind_label.as_str()),
        ("Target", "Spatial")
    );
    assert_eq!(target.update_mode, BindingUpdateMode::Live);
    assert!(target.read, "the homing target reads it");
    let fields: Vec<(&str, bool)> = target
        .fields
        .iter()
        .map(|field| (field.label.as_str(), field.required))
        .collect();
    assert_eq!(fields, [("Position", true), ("Linear Velocity", false)]);
    let source = &interface.bindings[1];
    assert_eq!(source.update_mode, BindingUpdateMode::SnapshotOnSpawn);
    assert!(!source.read, "declared but read by nothing");

    use aestra_runtime::EventChannel::{Declared, Runtime, Timeline};
    let events: Vec<(&str, &str, aestra_runtime::EventChannel)> = interface
        .output_events
        .iter()
        .map(|event| (event.kind.as_str(), event.raised_by.as_str(), event.channel))
        .collect();
    assert_eq!(
        events,
        [
            ("impact", "Sparks", Runtime),
            ("target_lost", "Sparks", Runtime),
            ("target_acquired", "Sparks", Runtime),
            ("finished", "Homing Bolt", Runtime),
            ("whoosh", "Launch", Timeline),
            (aestra_runtime::CUE_PLAY_SOUND, "Boom", Timeline),
            ("Exploded", "", Declared),
        ]
    );
    let inputs: Vec<(&str, bool, usize)> = interface
        .input_events
        .iter()
        .map(|input| (input.name.as_str(), input.built_in, input.fields.len()))
        .collect();
    assert_eq!(
        inputs,
        [
            (aestra_runtime::INPUT_RESTART, true, 0),
            (aestra_runtime::INPUT_STOP_EMITTING, true, 0),
            (aestra_runtime::INPUT_KILL, true, 0),
            ("Detonate", false, 1),
        ]
    );
    assert_eq!(
        interface.input_events[3].fields[0].field_type,
        aestra_core::EventFieldType::Vec3
    );
    assert_eq!(interface.world.len(), 1);
    assert_eq!(interface.world[0].label, "Physics Query");
    assert_eq!(
        interface.world[0].availability,
        HostInputAvailability::ForwardOnly
    );
}
