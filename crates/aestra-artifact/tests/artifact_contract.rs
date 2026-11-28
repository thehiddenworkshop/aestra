use aestra_artifact::{
    ARTIFACT_MAGIC, ArtifactError, CURRENT_ARTIFACT_VERSION, decode_effect, encode_effect,
};

use aestra_compiler::EffectCompiler;
use aestra_core::{
    AssetId, AssetKind, ChoreographyEvent, ChoreographyEventId, ChoreographyEventPayload, Curve,
    CurveKey, EffectAsset, EffectClip, EffectClipSeed, EffectId, EffectParameter,
    EffectPlaybackMode, Emitter, MaterialId, MaterialParameterId, MaterialProgramId,
    ModuleParameters, ParameterId, RendererId, UvRect, Value,
    material::{
        MaterialEvaluationDomain, MaterialExpression, MaterialExpressionKind, MaterialInput,
        MaterialInstance, MaterialParameter, MaterialParameterValue, MaterialProgram,
        MaterialProgramRef, MaterialRenderState, MaterialSamplerDescriptor,
        MaterialTextureColorSpace, MaterialTextureDescriptor, MaterialValue, MaterialValueType,
    },
};
use aestra_gpu::GpuEffectArtifact;
use aestra_runtime::{
    CompiledAsset, CompiledFlipbook, CompiledMaterial, CompiledParameterOverride, EffectInstance,
    Expression, MaterialColorPlan, ParameterSlot, RendererCapability, RendererPlan,
    RendererPlanKind, RuntimeValue,
};

#[test]
fn explicit_velocity_distributions_survive_compiled_artifact_round_trips() {
    for mode in aestra_core::VelocityDistribution::ALL {
        let mut effect = EffectAsset::new("Velocity", 2.0);
        let mut emitter = Emitter::basic_sprite("Shell", 2.0);
        if let ModuleParameters::Initialize {
            velocity_distribution,
            ..
        } = &mut emitter.modules[2].parameters
        {
            *velocity_distribution = mode;
        }
        effect.emitters.push(emitter);
        let compiled = EffectCompiler::default().compile(&effect).unwrap();
        let bytes = encode_effect(&compiled).unwrap();
        assert_eq!(decode_effect(&bytes).unwrap(), compiled);
        if mode.is_legacy() {
            assert!(
                !std::str::from_utf8(&bytes)
                    .unwrap()
                    .contains("velocity_distribution")
            );
        }
    }
}

#[test]
fn host_motion_round_trips_and_edits_invalidate_only_affected_instance_history() {
    let effect = EffectAsset::from_ron(include_str!(
        "../../../assets/test/effects/moving_trail_lab.aestra.ron"
    ))
    .unwrap();
    assert_eq!(
        EffectAsset::from_ron(&effect.to_pretty_ron().unwrap()).unwrap(),
        effect
    );
    let program = MaterialProgram::from_ron(include_str!(
        "../../../assets/test/materials/trail_lab.aestra.material.ron"
    ))
    .unwrap();
    let compiled = EffectCompiler::default()
        .compile_with_material_programs(
            &effect,
            &std::collections::BTreeMap::from([(program.id, program)]),
        )
        .unwrap();
    let restored = decode_effect(&encode_effect(&compiled).unwrap()).unwrap();
    assert_eq!(restored, compiled);
    let mut instance = EffectInstance::new(std::sync::Arc::new(restored));
    let other = instance.clone();
    let original = instance.host_transform_track().cloned();
    assert_eq!(
        instance.host_transform_at(1.5).translation,
        [25.0, 15.0, 0.0]
    );
    assert_eq!(
        instance.host_transform_at(4.5),
        instance.host_transform_at(1.5)
    );
    instance.set_host_transform_track(original.clone());
    assert_eq!(instance.history_revision(), 0);
    instance.seek(1.5);
    assert_eq!(instance.history_revision(), 0);
    let epoch = instance.history_epoch();
    instance.set_host_transform_track(None);
    assert_eq!(instance.history_epoch(), epoch + 1);
    assert_eq!(instance.history_revision(), 1);
    assert_eq!(
        instance.host_transform_at(1.5),
        aestra_core::EmitterTransform::default()
    );
    assert_eq!(other.host_transform_track(), original.as_ref());
    instance.set_host_transform_track(original);
    assert_eq!(instance.history_revision(), 2);

    let malformed = String::from_utf8(encode_effect(&compiled).unwrap())
        .unwrap()
        .replace("time:1.5,value:", "time:0.0,value:");
    assert!(
        matches!(decode_effect(malformed.as_bytes()), Err(ArtifactError::InvalidData { path, .. }) if path == "effect.host_transform_track")
    );
    let mut legacy = compiled;
    legacy.host_transform_track = None;
    let bytes = encode_effect(&legacy).unwrap();
    assert!(
        !std::str::from_utf8(&bytes)
            .unwrap()
            .contains("host_transform_track")
    );
    assert_eq!(decode_effect(&bytes).unwrap(), legacy);
}

#[test]
fn interpolation_modes_survive_compiled_artifact_round_trips() {
    for mode in [
        aestra_core::CurveInterpolation::Step,
        aestra_core::CurveInterpolation::Linear,
        aestra_core::CurveInterpolation::Smooth,
    ] {
        let mut effect = EffectAsset::new("Curve interpolation", 2.0);
        let mut emitter = Emitter::basic_sprite("Emitter", 2.0);
        for module in &mut emitter.modules {
            if let ModuleParameters::Appearance { size, opacity, .. } = &mut module.parameters {
                size.interpolation = mode;
                opacity.interpolation = mode;
            }
        }
        effect.emitters.push(emitter);
        let mut track = aestra_core::HostTransformTrack::from_pose_keys(
            vec![
                aestra_core::HostTransformKey {
                    time: 0.0,
                    transform: Default::default(),
                },
                aestra_core::HostTransformKey {
                    time: 2.0,
                    transform: aestra_core::EmitterTransform {
                        translation: [4.0, 0.0, 0.0],
                        ..Default::default()
                    },
                },
            ],
            false,
        );
        track.curves.translation[0].interpolation = mode;
        track.curves.rotation.interpolation = mode;
        effect.host_transform_track = Some(track);
        let compiled = EffectCompiler::default().compile(&effect).unwrap();
        let restored = decode_effect(&encode_effect(&compiled).unwrap()).unwrap();
        assert_eq!(restored, compiled);
    }
}

#[test]
fn mesh_renderer_and_material_domain_survive_artifact_round_trip() {
    let effect = EffectAsset::from_ron(include_str!(
        "../../../assets/test/effects/mesh_material_lab.aestra.ron"
    ))
    .unwrap();
    let program = MaterialProgram::from_ron(include_str!(
        "../../../assets/test/materials/mesh_material_lab.aestra.material.ron"
    ))
    .unwrap();
    let compiled = EffectCompiler::default()
        .compile_with_material_programs(
            &effect,
            &std::collections::BTreeMap::from([(program.id, program)]),
        )
        .unwrap();
    let restored = decode_effect(&encode_effect(&compiled).unwrap()).unwrap();
    assert!(
        restored.material_programs[0]
            .outputs
            .vertex_offset
            .is_some()
    );
    assert_eq!(restored, compiled);
    assert!(matches!(
        restored.emitters[0].renderers[0].kind,
        RendererPlanKind::Mesh { .. }
    ));
}

#[test]
fn ribbon_renderer_material_inputs_and_width_survive_artifact_round_trip() {
    let effect = EffectAsset::from_ron(include_str!(
        "../../../assets/test/effects/ribbon_lab.aestra.ron"
    ))
    .unwrap();
    let program = MaterialProgram::from_ron(include_str!(
        "../../../assets/test/materials/ribbon_lab.aestra.material.ron"
    ))
    .unwrap();
    let compiled = EffectCompiler::default()
        .compile_with_material_programs(
            &effect,
            &std::collections::BTreeMap::from([(program.id, program)]),
        )
        .unwrap();
    let restored = decode_effect(&encode_effect(&compiled).unwrap()).unwrap();
    assert_eq!(restored, compiled);
    assert!(matches!(
        restored.emitters[0].renderers[0].kind,
        RendererPlanKind::Ribbon {
            width: 0.35,
            strand_count: 3
        }
    ));
    assert!(
        restored
            .requirements
            .renderers
            .contains(&RendererCapability::RibbonParticles)
    );
    let gpu = GpuEffectArtifact::from_instance(&EffectInstance::new(std::sync::Arc::new(restored)))
        .unwrap();
    assert_eq!(gpu.emitters[0]._turbulence_padding, 3);
    assert_eq!(gpu.renderers[0].renderer_kind, 3);
    assert_eq!(f32::from_bits(gpu.renderers[0].attribute_flags.y), 0.35);
    // Artifacts predating strand grouping remain one strand without migration.
    let legacy = String::from_utf8(encode_effect(&compiled).unwrap()).unwrap();
    assert!(legacy.contains(",strand_count:3"));
    let legacy = legacy.replace(",strand_count:3", "");
    let legacy = decode_effect(legacy.as_bytes()).unwrap();
    assert!(matches!(
        legacy.emitters[0].renderers[0].kind,
        RendererPlanKind::Ribbon {
            strand_count: 1,
            ..
        }
    ));
}

#[test]
fn beam_renderer_survives_artifact_round_trip_and_packs_its_local_endpoints() {
    let mut effect = EffectAsset::from_ron(include_str!(
        "../../../sample-project/effects/pixel_beam.aestra.ron"
    ))
    .unwrap();
    let program = MaterialProgram::from_ron(include_str!(
        "../../../sample-project/materials/ribbon_lab.aestra.material.ron"
    ))
    .unwrap();
    let programs = std::collections::BTreeMap::from([(program.id, program)]);
    effect.emitters[0].transform.rotation = [0.0, 0.0, 1.0, 0.0];
    let compiler = EffectCompiler::default();
    let compiled = compiler
        .compile_with_material_programs(&effect, &programs)
        .unwrap();
    let restored = decode_effect(&encode_effect(&compiled).unwrap()).unwrap();
    assert_eq!(restored, compiled);
    let RendererPlanKind::Beam { start, end, width } = restored.emitters[0].renderers[0].kind
    else {
        panic!("expected beam geometry");
    };
    let gpu = GpuEffectArtifact::from_instance(&EffectInstance::new(std::sync::Arc::new(restored)))
        .unwrap();
    assert_eq!(gpu.renderers[0].renderer_kind, 5);
    assert_eq!(
        gpu.renderers[0].frames[0].to_array(),
        [-start[0], -start[1], 0.0, width]
    );
    assert_eq!(
        gpu.renderers[0].frames[1].to_array(),
        [-end[0], -end[1], 0.0, 0.0]
    );
    assert!(gpu.bounds_half_extents.x > 62.0);
    assert!(gpu.bounds_half_extents.y > 29.0);

    effect.emitters[0].renderers[0].properties = aestra_core::RendererProperties::Beam {
        start,
        end: start,
        width,
    };
    assert!(
        compiler
            .compile_with_material_programs(&effect, &programs)
            .is_err()
    );
}

#[test]
fn compiled_effect_round_trip_preserves_runtime_and_gpu_behavior() {
    let mut compiled = compiled_fixture();
    compiled.optimizations.material_function_calls_authored = 9;
    compiled.optimizations.material_function_calls_eliminated = 4;
    compiled.optimizations.material_function_calls_live = 5;
    compiled.optimizations.material_common_subexpressions = 7;
    compiled.optimizations.material_specialized_parameter_reads = 11;
    compiled.optimizations.material_pruned_static_branches = 13;
    compiled.optimizations.material_pruned_features = 17;
    compiled.optimizations.material_texture_samples_authored = 19;
    compiled.optimizations.material_texture_samples_eliminated = 7;
    compiled.optimizations.material_texture_samples_live = 12;
    let bytes = encode_effect(&compiled).unwrap();
    let text = std::str::from_utf8(&bytes).unwrap();
    assert!(text.contains(ARTIFACT_MAGIC));
    assert!(text.contains(&format!("format_version:{CURRENT_ARTIFACT_VERSION}")));
    assert!(text.contains("material_programs"));
    assert!(text.contains("material_instances"));
    assert!(text.contains("SampleTextureLevel"));
    assert!(text.contains("SampleTextureGradient"));
    assert!(text.contains("DerivativeX"));
    assert!(text.contains("DerivativeY"));

    let reloaded = decode_effect(&bytes).unwrap();
    assert_eq!(reloaded, compiled);

    for time in [0.0, 0.4, 1.1, 1.9] {
        let mut original_samples = Vec::new();
        let mut reloaded_samples = Vec::new();
        aestra_runtime::evaluate(&compiled, time, 0x5eed, &mut original_samples);
        aestra_runtime::evaluate(&reloaded, time, 0x5eed, &mut reloaded_samples);
        assert_eq!(reloaded_samples, original_samples);
    }

    let parameter = compiled.parameters[0].source;
    let mut original_instance = EffectInstance::with_seed(compiled.into(), 0x5eed);
    let mut reloaded_instance = EffectInstance::with_seed(reloaded.into(), 0x5eed);
    original_instance
        .set_parameter(parameter, Value::Scalar(14.0))
        .unwrap();
    reloaded_instance
        .set_parameter(parameter, Value::Scalar(14.0))
        .unwrap();
    original_instance.advance(1.1);
    reloaded_instance.advance(1.1);

    let mut original_samples = Vec::new();
    let mut reloaded_samples = Vec::new();
    original_instance.evaluate(&mut original_samples);
    reloaded_instance.evaluate(&mut reloaded_samples);
    assert_eq!(reloaded_samples, original_samples);

    let original_gpu = GpuEffectArtifact::from_instance(&original_instance).unwrap();
    let reloaded_gpu = GpuEffectArtifact::from_instance(&reloaded_instance).unwrap();
    assert_eq!(reloaded_gpu.total_slots, original_gpu.total_slots);
    assert_eq!(
        reloaded_gpu.bounds_half_extents,
        original_gpu.bounds_half_extents
    );
    assert_eq!(
        format!("{:?}", reloaded_gpu.emitters),
        format!("{:?}", original_gpu.emitters)
    );
    assert_eq!(
        format!("{:?}", reloaded_gpu.renderers),
        format!("{:?}", original_gpu.renderers)
    );
}

#[test]
fn trail_lab_round_trip_preserves_bounded_history_contract() {
    let effect = EffectAsset::from_ron(include_str!(
        "../../../assets/test/effects/trail_lab.aestra.ron"
    ))
    .unwrap();
    let program = MaterialProgram::from_ron(include_str!(
        "../../../assets/test/materials/trail_lab.aestra.material.ron"
    ))
    .unwrap();
    let compiled = EffectCompiler::default()
        .compile_with_material_programs(
            &effect,
            &std::collections::BTreeMap::from([(program.id, program)]),
        )
        .unwrap();
    let restored = decode_effect(&encode_effect(&compiled).unwrap()).unwrap();
    assert_eq!(restored, compiled);
    assert!(matches!(
        restored.emitters[0].renderers[0].kind,
        RendererPlanKind::Trail {
            max_points: 64,
            max_trails: 64,
            sampling: aestra_core::TrailSamplingMode::Distance,
            sample_distance: 1.0,
            curve_tolerance: 0.01,
            uv_mode: aestra_core::TrailUvMode::Tile,
            tile_length: 8.0,
            ..
        }
    ));
    let instance = EffectInstance::new(std::sync::Arc::new(restored));
    let gpu = GpuEffectArtifact::from_instance(&instance).unwrap();
    let dynamic = GpuEffectArtifact::dynamics_from_instance(&instance).unwrap();
    assert_eq!(gpu.particles.len(), 32 + 1 + 64 * 64);
    assert_eq!(dynamic.storage_records as usize, gpu.particles.len());
    assert_eq!(gpu.total_slots, 32);
    assert_eq!(gpu.emitters[0].trail_offset, 32);
    assert_eq!(gpu.emitters[0].trail_sampling, 1);
    assert_eq!(gpu.emitters[0].trail_distance, 1.0);
    assert_eq!(gpu.renderers[0].attribute_flags.z, 32);
    assert_eq!(gpu.renderers[0].renderer_kind, 4);
    assert_eq!(gpu.renderers[0].frame_count, 64);
    assert_eq!(gpu.renderers[0].playback_mode, 64);
    assert_eq!(gpu.renderers[0].flipbook_flags, 1);
    assert_eq!(gpu.renderers[0].frames[0].x, 8.0);

    // Older version-1 artifacts omitted this field and used one owner per parent.
    let legacy = String::from_utf8(encode_effect(&compiled).unwrap())
        .unwrap()
        .replace(",max_trails:64", "")
        .replace(",sampling:Distance", "")
        .replace(",sample_distance:1.0", "")
        .replace(",curve_tolerance:0.01", "")
        .replace(",uv_mode:Tile", "")
        .replace(",tile_length:8.0", "")
        .replace(",end_cap:Flat", "");
    let legacy = decode_effect(legacy.as_bytes()).unwrap();
    assert!(matches!(
        legacy.emitters[0].renderers[0].kind,
        RendererPlanKind::Trail {
            max_trails: 0,
            end_cap: aestra_core::TrailEndCap::Flat,
            ..
        }
    ));
    let legacy =
        GpuEffectArtifact::from_instance(&EffectInstance::new(std::sync::Arc::new(legacy)))
            .unwrap();
    assert_eq!(legacy.particles.len(), 32 + 1 + 32 * 64);
    assert_eq!(legacy.emitters[0].trail_sampling, 0);
    assert_eq!(legacy.emitters[0].trail_distance, 0.1);
    assert_eq!(legacy.emitters[0].trail_tolerance, 0.01);
    assert_eq!(legacy.renderers[0].flipbook_flags, 0);
    assert_eq!(legacy.renderers[0].frames[0].x, 1.0);
    let mut adaptive = compiled.clone();
    if let RendererPlanKind::Trail {
        sampling,
        curve_tolerance,
        ..
    } = &mut adaptive.emitters[0].renderers[0].kind
    {
        *sampling = aestra_core::TrailSamplingMode::Adaptive;
        *curve_tolerance = 0.05;
    }
    let decoded = decode_effect(&encode_effect(&adaptive).unwrap()).unwrap();
    assert_eq!(adaptive, decoded);
    let gpu = GpuEffectArtifact::from_instance(&EffectInstance::new(std::sync::Arc::new(decoded)))
        .unwrap();
    assert_eq!(gpu.emitters[0].trail_sampling, 2);
    assert_eq!(gpu.emitters[0].trail_tolerance, 0.05);
    let mut rounded = compiled.clone();
    if let RendererPlanKind::Trail { end_cap, .. } = &mut rounded.emitters[0].renderers[0].kind {
        *end_cap = aestra_core::TrailEndCap::Rounded;
    }
    assert_eq!(
        decode_effect(&encode_effect(&rounded).unwrap()).unwrap(),
        rounded
    );
}

#[test]
fn current_artifacts_without_material_optimizer_statistics_decode_with_zero_defaults() {
    let mut compiled = compiled_fixture();
    compiled.optimizations.material_function_calls_authored = 9;
    compiled.optimizations.material_function_calls_eliminated = 4;
    compiled.optimizations.material_function_calls_live = 5;
    compiled.optimizations.material_common_subexpressions = 7;
    compiled.optimizations.material_specialized_parameter_reads = 11;
    compiled.optimizations.material_pruned_static_branches = 13;
    compiled.optimizations.material_pruned_features = 17;
    compiled.optimizations.material_texture_samples_authored = 19;
    compiled.optimizations.material_texture_samples_eliminated = 7;
    compiled.optimizations.material_texture_samples_live = 12;
    let text = String::from_utf8(encode_effect(&compiled).unwrap()).unwrap();
    let legacy = text
        .replacen(",material_function_calls_authored:9", "", 1)
        .replacen(",material_function_calls_eliminated:4", "", 1)
        .replacen(",material_function_calls_live:5", "", 1)
        .replacen(",material_common_subexpressions:7", "", 1)
        .replacen(",material_specialized_parameter_reads:11", "", 1)
        .replacen(",material_pruned_static_branches:13", "", 1)
        .replacen(",material_pruned_features:17", "", 1)
        .replacen(",material_texture_samples_authored:19", "", 1)
        .replacen(",material_texture_samples_eliminated:7", "", 1)
        .replacen(",material_texture_samples_live:12", "", 1);
    assert_ne!(legacy, text);

    let decoded = decode_effect(legacy.as_bytes()).unwrap();

    assert_eq!(decoded.optimizations.material_common_subexpressions, 0);
    assert_eq!(
        decoded.optimizations.material_specialized_parameter_reads,
        0
    );
    assert_eq!(decoded.optimizations.material_pruned_static_branches, 0);
    assert_eq!(decoded.optimizations.material_pruned_features, 0);
    assert_eq!(decoded.optimizations.material_texture_samples_authored, 0);
    assert_eq!(decoded.optimizations.material_texture_samples_eliminated, 0);
    assert_eq!(decoded.optimizations.material_texture_samples_live, 0);
    assert_eq!(decoded.optimizations.material_function_calls_authored, 0);
    assert_eq!(decoded.optimizations.material_function_calls_eliminated, 0);
    assert_eq!(decoded.optimizations.material_function_calls_live, 0);
}

#[test]
fn artifact_rejects_wrong_magic_and_future_versions_structurally() {
    let bytes = encode_effect(&compiled_fixture()).unwrap();
    let text = String::from_utf8(bytes).unwrap();

    let wrong_magic = text.replacen(ARTIFACT_MAGIC, "NOT-AESTRA", 1);
    assert!(matches!(
        decode_effect(wrong_magic.as_bytes()),
        Err(ArtifactError::InvalidMagic { found }) if found == "NOT-AESTRA"
    ));

    let future = text.replacen(
        &format!("format_version:{CURRENT_ARTIFACT_VERSION}"),
        "format_version:999",
        1,
    );
    assert!(matches!(
        decode_effect(future.as_bytes()),
        Err(ArtifactError::UnsupportedVersion { found: 999 })
    ));

    let legacy = text.replacen(
        &format!("format_version:{CURRENT_ARTIFACT_VERSION}"),
        "format_version:1",
        1,
    );
    assert!(matches!(
        decode_effect(legacy.as_bytes()),
        Err(ArtifactError::UnsupportedVersion { found: 1 })
    ));

    let invalid_slot = text.replacen("Parameter(0)", "Parameter(99)", 1);
    assert_ne!(invalid_slot, text);
    assert!(matches!(
        decode_effect(invalid_slot.as_bytes()),
        Err(ArtifactError::InvalidData { path, message })
            if path.contains("spawn_rate") && message.contains("out of bounds")
    ));
}

fn compiled_fixture() -> aestra_runtime::CompiledEffect {
    let parameter = EffectParameter {
        id: ParameterId::from_u128(0x100),
        name: "Spawn Rate".into(),
        default: Value::Scalar(7.0),
        exposed: true,
    };
    let mut effect = EffectAsset::new("Artifact fixture", 2.0);
    effect.id = EffectId::from_u128(0x101);
    effect.playback_mode = EffectPlaybackMode::LoopContinuous;
    effect.parameters.push(parameter.clone());

    let mut emitter = Emitter::basic_sprite("Artifact emitter", effect.duration);
    emitter.id = aestra_core::EmitterId::from_u128(0x102);
    emitter.max_particles = 48;
    for module in &mut emitter.modules {
        match &mut module.parameters {
            ModuleParameters::Emission {
                spawn_rate,
                burst_count,
            } => {
                *spawn_rate = 7.0;
                *burst_count = 3;
                module.bindings.insert("spawn_rate".into(), parameter.id);
            }
            ModuleParameters::Appearance { size, .. } => {
                *size = Curve::new(vec![
                    CurveKey::new(0.0, 0.5),
                    CurveKey::new(0.45, 2.0),
                    CurveKey::new(1.0, 0.1),
                ]);
            }
            _ => {}
        }
    }
    let semantic_material = MaterialId::from_u128(0x110);
    let semantic_parameter = MaterialParameterId::from_u128(0x111);
    let semantic_texture_parameter = MaterialParameterId::from_u128(0x113);
    let texture = AssetId::from_u128(0x106);
    let mut semantic_program = MaterialProgram::additive_sprite("Artifact semantic material");
    semantic_program.id = MaterialProgramId::from_u128(0x112);
    semantic_program.parameters.push(MaterialParameter {
        id: semantic_parameter,
        name: "Intensity".into(),
        value_type: MaterialValueType::Float,
        evaluation_domain: MaterialEvaluationDomain::Effect,
        default: Some(MaterialValue::Float(1.0)),
    });
    semantic_program.parameters.push(MaterialParameter {
        id: semantic_texture_parameter,
        name: "Texture".into(),
        value_type: MaterialValueType::Texture2D(MaterialTextureDescriptor {
            color_space: MaterialTextureColorSpace::SrgbColor,
            sampler: MaterialSamplerDescriptor::default(),
        }),
        evaluation_domain: MaterialEvaluationDomain::Instance,
        default: Some(MaterialValue::Texture2D(texture)),
    });
    let texture_expression = aestra_core::MaterialExpressionId::from_u128(0x114);
    let uv_expression = aestra_core::MaterialExpressionId::from_u128(0x115);
    let level_expression = aestra_core::MaterialExpressionId::from_u128(0x116);
    let sample_expression = aestra_core::MaterialExpressionId::from_u128(0x117);
    let ddx_expression = aestra_core::MaterialExpressionId::from_u128(0x118);
    let ddy_expression = aestra_core::MaterialExpressionId::from_u128(0x119);
    let gradient_sample_expression = aestra_core::MaterialExpressionId::from_u128(0x11A);
    semantic_program.expressions.extend([
        MaterialExpression {
            id: texture_expression,
            kind: MaterialExpressionKind::Parameter(semantic_texture_parameter),
        },
        MaterialExpression {
            id: uv_expression,
            kind: MaterialExpressionKind::Input(MaterialInput::Uv0),
        },
        MaterialExpression {
            id: level_expression,
            kind: MaterialExpressionKind::Constant(MaterialValue::Float(1.0)),
        },
        MaterialExpression {
            id: sample_expression,
            kind: MaterialExpressionKind::SampleTextureLevel {
                texture: texture_expression,
                uv: uv_expression,
                level: level_expression,
            },
        },
        MaterialExpression {
            id: ddx_expression,
            kind: MaterialExpressionKind::DerivativeX {
                value: uv_expression,
            },
        },
        MaterialExpression {
            id: ddy_expression,
            kind: MaterialExpressionKind::DerivativeY {
                value: uv_expression,
            },
        },
        MaterialExpression {
            id: gradient_sample_expression,
            kind: MaterialExpressionKind::SampleTextureGradient {
                texture: texture_expression,
                uv: uv_expression,
                ddx: ddx_expression,
                ddy: ddy_expression,
            },
        },
    ]);
    semantic_program.outputs.color = gradient_sample_expression;
    emitter.renderers[0].material = semantic_material;
    effect.material_instances.push(MaterialInstance {
        id: semantic_material,
        program: MaterialProgramRef::Project(semantic_program.id),
        values: std::collections::BTreeMap::from([(
            semantic_parameter,
            MaterialParameterValue::EffectParameter(parameter.id),
        )]),
        render_state: MaterialRenderState::additive_sprite(),
    });
    effect.emitters.push(emitter);

    let mut event = ChoreographyEvent::new(
        "Impact",
        1.0,
        ChoreographyEventPayload::GameplayNotify {
            topic: "artifact.impact".into(),
        },
    );
    event.id = ChoreographyEventId::from_u128(0x103);
    effect.choreography_events.push(event);

    let child = EffectId::from_u128(0x104);
    let mut clip = EffectClip::new(child, 0.25, 1.5);
    clip.id = aestra_core::EffectClipId::from_u128(0x105);
    clip.source_offset = 0.1;
    clip.seed = EffectClipSeed::Fixed(42);
    effect.effect_clips.push(clip);

    let mut compiled = EffectCompiler::default()
        .compile_with_material_programs(
            &effect,
            &std::collections::BTreeMap::from([(semantic_program.id, semantic_program)]),
        )
        .unwrap();
    compiled.effect_clips[0].parameter_overrides = vec![CompiledParameterOverride {
        source: parameter.id,
        slot: ParameterSlot(0),
        value: RuntimeValue::Scalar(11.0),
    }];

    let flipbook = AssetId::from_u128(0x107);
    let material = MaterialId::from_u128(0x108);
    compiled.assets = vec![
        CompiledAsset {
            source: texture,
            name: "Particle texture".into(),
            kind: AssetKind::Texture,
            path: "textures/particle.png".into(),
        },
        CompiledAsset {
            source: flipbook,
            name: "Particle flipbook".into(),
            kind: AssetKind::Flipbook,
            path: "flipbooks/particle.ron".into(),
        },
    ];
    compiled.flipbooks = vec![CompiledFlipbook {
        source: flipbook,
        name: "Particle flipbook".into(),
        texture,
        frames: vec![
            UvRect {
                min: [0.0, 0.0],
                max: [0.5, 1.0],
            },
            UvRect {
                min: [0.5, 0.0],
                max: [1.0, 1.0],
            },
        ],
        frame_rate: 12.0,
        frame_ends: vec![0.125, 0.375],
        looping: true,
    }];
    compiled.materials = vec![CompiledMaterial {
        source: material,
        name: "Artifact material".into(),
        blend: aestra_core::BlendMode::Additive,
        softness: Expression::Constant(0.4),
        color: MaterialColorPlan::ParticleColor,
        texture: Some(texture),
        uv: UvRect::FULL,
    }];
    compiled.emitters[0].renderers = vec![
        RendererPlan {
            source: RendererId::from_u128(0x109),
            material,
            kind: RendererPlanKind::Sprite,
        },
        RendererPlan {
            source: RendererId::from_u128(0x10a),
            material,
            kind: RendererPlanKind::Flipbook {
                flipbook,
                time_source: aestra_core::FlipbookTimeSource::ParticleAge,
                playback: aestra_core::FlipbookPlaybackMode::PingPong,
                random_start: true,
            },
        },
    ];
    compiled
        .requirements
        .renderers
        .insert(RendererCapability::FlipbookParticles);
    compiled
}

#[test]
fn spatial_flow_survives_offline_baking_with_its_seed_and_coordinate_contract() {
    let mut source = EffectAsset::new("Flow artifact", 4.0);
    let mut emitter = Emitter::basic_sprite("Smoke", 4.0);
    let flow = aestra_core::spatial_flow::SpatialFlow {
        seed: u32::MAX,
        space: aestra_core::spatial_flow::FlowSpace::World,
        ..Default::default()
    };
    emitter
        .modules
        .push(aestra_core::ModuleInstance::spatial_flow(flow));
    source.emitters.push(emitter);
    let compiled = EffectCompiler::default().compile(&source).unwrap();
    let restored = decode_effect(&encode_effect(&compiled).unwrap()).unwrap();
    assert_eq!(restored.emitters[0].spatial_flow, Some(flow));
    assert_eq!(
        restored.emitters[0].simulation_class,
        compiled.emitters[0].simulation_class
    );
    let mut malformed = compiled;
    malformed.emitters[0].simulation_class = aestra_runtime::SimulationClass::Analytic;
    assert!(decode_effect(&encode_effect(&malformed).unwrap()).is_err());
}

#[test]
fn sampling_survives_baking_and_rejects_invalid_configuration() {
    use aestra_core::particle_sampling::*;
    let mut source = EffectAsset::new("Sampling artifact", 4.0);
    let mut emitter = Emitter::basic_sprite("Shell", 4.0);
    let sampling = ParticleSampling {
        seed: u32::MAX,
        sequence_count: 7,
        ..Default::default()
    };
    emitter
        .modules
        .push(aestra_core::ModuleInstance::particle_sampling(sampling));
    source.emitters.push(emitter);
    let mut compiled = EffectCompiler::default().compile(&source).unwrap();
    let restored = decode_effect(&encode_effect(&compiled).unwrap()).unwrap();
    assert_eq!(restored.emitters[0].particle_sampling, Some(sampling));
    compiled.emitters[0]
        .particle_sampling
        .as_mut()
        .unwrap()
        .directions = SamplingMode::Stratified;
    assert!(
        decode_effect(&encode_effect(&compiled).unwrap()).is_err(),
        "malformed artifacts must not bypass velocity compatibility"
    );
    compiled.emitters[0]
        .particle_sampling
        .as_mut()
        .unwrap()
        .directions = SamplingMode::Legacy;
    compiled.emitters[0]
        .particle_sampling
        .as_mut()
        .unwrap()
        .sequence_count = 0;
    assert!(decode_effect(&encode_effect(&compiled).unwrap()).is_err());
}
