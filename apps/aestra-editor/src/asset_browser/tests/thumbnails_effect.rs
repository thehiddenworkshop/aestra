use super::*;
use aestra_core::{EffectAsset, Emitter};

fn project() -> ResolvedEffectProject {
    let mut root = EffectAsset::new("Thumbnail", 3.0);
    root.emitters.push(Emitter::basic_sprite("Particles", 3.0));
    ResolvedEffectProject {
        root,
        dependencies: BTreeMap::new(),
        material_programs: BTreeMap::new(),
        material_functions: BTreeMap::new(),
    }
}

#[test]
fn sample_time_is_deterministic_and_bounded() {
    assert_eq!(sample_time(3.0).unwrap(), 1.5);
    assert_eq!(sample_time(10.0).unwrap(), 2.0);
    assert!(sample_time(f32::NAN).is_err());
    assert!(sample_time(0.0).is_err());
}

#[cfg(any(windows, target_os = "linux"))]
#[test]
fn imported_aseprite_sheet_and_tags_prepare_textured_effect_thumbnails() {
    let source = tempfile::tempdir().unwrap();
    let path = source.path().join("sprite.json");
    std::fs::write(
        &path,
        r#"{
            "frames": [
                {
                    "frame": {"x":0,"y":0,"w":1,"h":1}, "rotated": false,
                    "spriteSourceSize": {"x":0,"y":0,"w":1,"h":1},
                    "sourceSize": {"w":1,"h":1}, "duration": 240
                },
                {
                    "frame": {"x":1,"y":0,"w":1,"h":1}, "rotated": false,
                    "spriteSourceSize": {"x":0,"y":0,"w":1,"h":1},
                    "sourceSize": {"w":1,"h":1}, "duration": 480
                }
            ],
            "meta": {
                "image":"sprite.png", "size":{"w":2,"h":1},
                "frameTags": [
                    {"name":"Flash","from":0,"to":1,"direction":"reverse","repeat":"1"},
                    {"name":"Hold","from":1,"to":1,"direction":"forward"}
                ]
            }
        }"#,
    )
    .unwrap();
    image::RgbaImage::from_raw(2, 1, vec![230, 10, 10, 255, 10, 230, 10, 255])
        .unwrap()
        .save(source.path().join("sprite.png"))
        .unwrap();
    let root = tempfile::tempdir().unwrap();
    let content = ProjectContent::scan(root.path());
    let budget = aestra_gpu::MAX_FLIPBOOK_FRAMES;
    let sheet_effect = content
        .import_aseprite_sheet(content.source_tree().root(), &path, budget)
        .unwrap();
    let tagged_root = tempfile::tempdir().unwrap();
    let tagged_content = ProjectContent::scan(tagged_root.path());
    let tagged_effects = tagged_content
        .import_aseprite_tags(tagged_content.source_tree().root(), &path, budget)
        .unwrap();
    assert_eq!(tagged_effects.len(), 2);
    for (root, files) in [
        (root.path(), vec![sheet_effect]),
        (tagged_root.path(), tagged_effects),
    ] {
        let content = ProjectContent::scan(root);
        for path in files {
            let effect = EffectAsset::load_ron(path).unwrap();
            let saved = content
                .cached_effect_project_with_materials(&effect, BTreeMap::new())
                .unwrap();
            let thumbnail = prepare(saved, root, &AtomicBool::new(false)).unwrap();
            assert_eq!(thumbnail.players.len(), 1);
            assert_eq!(thumbnail.textures.len(), 1);
            assert_eq!(thumbnail.textures[0].0, root.join("sprite/atlas.png"));
            let mut particles = Vec::new();
            let instance = &thumbnail.players[0].instance;
            instance.evaluate(&mut particles);
            assert_eq!(particles.len(), 1);
            aestra_gpu::GpuEffectArtifact::dynamics_from_instance(instance).unwrap();
        }
    }
}

#[test]
fn sprite_distortion_and_palette_lighting_prepare_their_graph_functions() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sample-project");
    for name in ["sprite_distortion", "pixel_palette_lighting"] {
        let saved = fixture_project(&root, name);
        let prepared = prepare(saved, &root, &AtomicBool::new(false))
            .unwrap_or_else(|error| panic!("prepare {name}: {error}"));
        assert_eq!(prepared.players.len(), 1);
        assert!(!prepared.textures.is_empty());
    }
}

#[test]
fn smoke_effect_thumbnail_and_hover_prepare_keep_the_shared_function() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sample-project");
    let saved = fixture_project(&root, "smoke_material_lab");
    let original = saved.clone();
    let prepared = prepare(saved.clone(), &root, &AtomicBool::new(false)).unwrap();
    assert_eq!(prepared.players.len(), 1);
    assert_eq!(prepared.players[0].simulation_time(), 2.0);
    for emitter in &prepared.players[0].effect().emitters {
        for renderer in &emitter.renderers {
            assert!(
                prepared.players[0]
                    .material_binding_for_emitter(renderer.material, emitter.source)
                    .is_some()
            );
        }
    }
    assert_eq!(saved.root, original.root);
    assert_eq!(saved.material_functions, original.material_functions);
    let mut edited = saved.clone();
    let function = edited
        .material_functions
        .values_mut()
        .find(|f| super::super::material::shared_smoke_function(f))
        .unwrap();
    function
        .custom_wesl
        .as_mut()
        .unwrap()
        .source
        .push_str("\n// project-edited WESL");
    assert!(prepare(edited, &root, &AtomicBool::new(false)).is_err());
    let mut missing = saved.clone();
    missing.material_functions.clear();
    assert!(prepare(missing, &root, &AtomicBool::new(false)).is_err());
    let mut unrelated = saved;
    let mut function = original.material_functions.values().next().unwrap().clone();
    function.id = aestra_core::MaterialFunctionId::from_u128(0xDEAD);
    function.custom_wesl = None;
    unrelated.material_functions.insert(function.id, function);
    assert!(prepare(unrelated, &root, &AtomicBool::new(false)).is_ok());
}

#[test]
fn nested_noise_effect_thumbnails_keep_the_transitive_graph_and_reject_unbounded_or_custom_calls() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sample-project");
    let saved = fixture_project(&root, "noise_smoke_lab");
    let prepared = prepare(saved.clone(), &root, &AtomicBool::new(false)).unwrap();
    assert_eq!(prepared.players.len(), 1);
    assert!(prepared.radius.is_finite() && prepared.radius > 0.0);
    let program = saved.material_programs.values().next().unwrap();
    let deps =
        super::super::functions::effect_dependencies(program, &saved.material_functions).unwrap();
    assert_eq!(deps.len(), 1);
    let dependency = deps.first().unwrap();
    let mut functions = saved.material_functions.clone();
    let function = functions.get_mut(dependency).unwrap();
    let call = function
        .expressions
        .iter()
        .find(|e| matches!(e.kind, MaterialExpressionKind::FunctionCall { .. }))
        .unwrap()
        .clone();
    for i in 0..5 {
        let mut call = call.clone();
        call.id = aestra_core::MaterialExpressionId::from_u128(0xAA00 + i);
        function.expressions.push(call);
    }
    assert!(super::super::functions::effect_dependencies(program, &functions).is_none());
    let mut functions = saved.material_functions.clone();
    let function = functions.get_mut(dependency).unwrap();
    function.custom_wesl = Some(aestra_core::material::MaterialCustomWeslImplementation {
        source: "fn arbitrary() -> f32 { return 0.0; }".into(),
        entry_points: BTreeMap::new(),
        evaluation_domain: aestra_core::material::MaterialExpressionDomain::Particle,
    });
    assert!(super::super::functions::effect_dependencies(program, &functions).is_none());
}

#[test]
fn saved_players_and_framing_are_deterministic_and_do_not_modify_source() {
    let saved = project();
    let original = saved.root.clone();
    let flag = AtomicBool::new(false);
    let a = prepare(saved.clone(), Path::new("."), &flag).unwrap();
    let b = prepare(saved.clone(), Path::new("."), &flag).unwrap();
    assert_eq!(saved.root, original);
    assert_eq!(a.center, b.center);
    assert_eq!(a.radius, b.radius);
    assert!(a.radius > 0.0 && a.radius.is_finite());
    assert_eq!(a.players.len(), 1);
    assert_eq!(a.players[0].simulation_time(), 1.5);
    assert_eq!(a.players[0].instance.seed(), SEED);
}

#[test]
fn cancelled_effects_fail_and_large_particle_caps_are_preview_only() {
    assert_eq!(
        prepare(project(), Path::new("."), &AtomicBool::new(true))
            .err()
            .unwrap(),
        "Cancelled"
    );
    let mut saved = project();
    saved.root.emitters[0].max_particles = 4097;
    let prepared = prepare(saved.clone(), Path::new("."), &AtomicBool::new(false)).unwrap();
    assert_eq!(saved.root.emitters[0].max_particles, 4097);
    assert_eq!(prepared.players[0].effect().emitters[0].max_particles, 4096);
}

#[test]
fn empty_effect_uses_an_explained_fallback() {
    let mut saved = project();
    saved.root.emitters.clear();
    assert!(
        prepare(saved, Path::new("."), &AtomicBool::new(false))
            .err()
            .unwrap()
            .contains("No particles")
    );
}

#[test]
fn volume_only_fluid_examples_prepare_bounded_thumbnails_without_changing_the_asset() {
    aestra_fluid::link();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sample-project");
    for name in ["fluid_smoke", "fluid_sparse_plume", "fluid_fire"] {
        let saved = fixture_project(&root, name);
        let original = saved.clone();
        let prepared = prepare(saved.clone(), &root, &AtomicBool::new(false)).unwrap();
        assert_eq!(saved.root, original.root);
        assert!(prepared.center.is_finite() && prepared.radius.is_finite());
        assert_eq!(prepared.players.len(), 1);
        let preview = prepared.players[0].effect();
        assert!(requires_stage_progress(preview));
        volume::check_budget(preview).unwrap();
        let source = EffectCompiler::default().compile(&original.root).unwrap();
        let expected_bounds = volume::bounds(&source).unwrap().unwrap();
        let actual_bounds = volume::bounds(preview).unwrap().unwrap();
        assert!(actual_bounds.0.abs_diff_eq(expected_bounds.0, 0.001));
        assert!(actual_bounds.1.abs_diff_eq(expected_bounds.1, 0.001));
        for stage in preview.all_extension_stages() {
            assert!(stage.block.fields.iter().all(|field| {
                field.dims.iter().all(|dim| *dim <= 32) && field.stored_cells() <= 65 * 512
            }));
        }
        let again = prepare(saved, &root, &AtomicBool::new(false)).unwrap();
        assert_eq!(prepared.center, again.center);
        assert_eq!(prepared.radius, again.radius);
        let mut over_budget = (**preview).clone();
        over_budget.extension_stages[0].block.resources[0].bytes = 65 * 1024 * 1024;
        assert!(volume::check_budget(&over_budget).is_err());
    }
}

#[test]
fn liquid_fluid_examples_prepare_bounded_thumbnails_without_changing_the_asset() {
    aestra_fluid::link();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sample-project");
    for name in ["fluid_dam_break", "fluid_waterfall"] {
        let saved = fixture_project(&root, name);
        let original = saved.clone();
        let prepared = prepare(saved.clone(), &root, &AtomicBool::new(false)).unwrap();
        assert_eq!(saved.root, original.root);
        assert!(prepared.center.is_finite() && prepared.radius.is_finite());
        assert_eq!(prepared.players.len(), 1);
        let preview = prepared.players[0].effect();
        volume::check_budget(preview).unwrap();
        assert!(preview.emitters.iter().all(|e| e.max_particles <= 4096));
    }
}

#[test]
fn plugin_particle_thumbnail_does_not_wait_for_a_non_presenting_legacy_stage() {
    aestra_example_extension::link();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sample-project");
    let prepared = prepare(
        fixture_project(&root, "plugin_lab"),
        &root,
        &AtomicBool::new(false),
    )
    .unwrap();
    let effect = prepared.players[0].effect();
    assert!(effect.max_particles > 0);
    assert!(effect.all_extension_stages().next().is_some());
    assert!(!requires_stage_progress(effect));
}

fn trail_project(root: &Path) -> ResolvedEffectProject {
    fixture_project(root, "trail_lab")
}

fn fixture_project(root: &Path, name: &str) -> ResolvedEffectProject {
    let content = ProjectContent::scan(root);
    let asset = EffectAsset::load_ron(root.join(format!("effects/{name}.aestra.ron"))).unwrap();
    content
        .cached_effect_project_with_materials(&asset, BTreeMap::new())
        .unwrap()
}

#[test]
fn every_bundled_sample_effect_prepares_a_bounded_thumbnail() {
    aestra_fluid::link();
    aestra_example_extension::link();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sample-project");
    let mut names = std::fs::read_dir(root.join("effects"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter_map(|name| name.strip_suffix(".aestra.ron").map(str::to_owned))
        .collect::<Vec<_>>();
    names.sort();
    assert!(!names.is_empty());
    for name in names {
        let saved = fixture_project(&root, &name);
        let prepared = prepare(saved, &root, &AtomicBool::new(false))
            .unwrap_or_else(|error| panic!("{name} thumbnail preparation failed: {error}"));
        assert!(
            !prepared.players.is_empty(),
            "{name} has no preview players"
        );
        assert!(prepared.center.is_finite() && prepared.radius.is_finite());
        for player in &prepared.players {
            volume::check_budget(player.effect()).unwrap();
        }
    }
}

#[test]
fn mesh_effect_preserves_geometry_attributes_and_bounds_displacement() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/test");
    let saved = fixture_project(&root, "mesh_material_lab");
    let prepared = prepare(saved.clone(), &root, &AtomicBool::new(false)).unwrap();
    assert_eq!(prepared.meshes.len(), 1);
    let mesh = &prepared.meshes[0].1;
    for attribute in [
        Mesh::ATTRIBUTE_NORMAL,
        Mesh::ATTRIBUTE_UV_0,
        Mesh::ATTRIBUTE_UV_1,
        Mesh::ATTRIBUTE_TANGENT,
    ] {
        assert!(mesh.contains_attribute(attribute));
    }
    assert!(prepared.radius.is_finite() && prepared.radius > 0.0);
    let effect = prepared.players[0].effect();
    let program = effect
        .material_programs
        .iter()
        .find(|p| p.outputs.vertex_offset.is_some())
        .unwrap();
    let instance = effect
        .material_instances
        .iter()
        .find(|i| i.program.id() == program.id)
        .unwrap();
    assert!(displacement::radius(program, instance, 1.0).unwrap() > 1.0);
    let mut unsupported = program.clone();
    let output = unsupported.outputs.vertex_offset.unwrap();
    unsupported
        .expressions
        .iter_mut()
        .find(|e| e.id == output)
        .unwrap()
        .kind = MaterialExpressionKind::Input(aestra_core::material::MaterialInput::WorldPosition);
    assert!(displacement::radius(&unsupported, instance, 1.0).is_err());
    let again = prepare(saved, &root, &AtomicBool::new(false)).unwrap();
    assert_eq!(prepared.radius, again.radius);
    for reference in [
        "meshes/lab_cube.gltf#Mesh99/Primitive0",
        "../outside.gltf#Mesh0/Primitive0",
        "meshes/lab_cube.gltf#Scene0",
    ] {
        assert!(mesh::load_primitive(&root, reference, &AtomicBool::new(false)).is_err());
    }
}

#[test]
fn trail_fixture_has_bounded_history_and_framing() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/test");
    let prepared = prepare(trail_project(&root), &root, &AtomicBool::new(false)).unwrap();
    assert!(prepared.radius > 0.0);
    assert!(
        prepared
            .players
            .iter()
            .any(|p| p.effect().emitters.iter().any(|e| e
                .renderers
                .iter()
                .any(|r| matches!(r.kind, RendererPlanKind::Trail { .. }))))
    );
}

#[test]
fn texture_pixels_are_fresh_job_owned_and_paths_stay_in_the_project() {
    let root = tempfile::tempdir().unwrap();
    let mut saved = project();
    saved
        .root
        .assets
        .push(aestra_core::AssetDefinition::texture(
            "Sample",
            "sample.png",
        ));
    let file = root.path().join("sample.png");
    image::RgbaImage::from_pixel(4, 4, image::Rgba([255, 0, 0, 255]))
        .save(&file)
        .unwrap();
    let first = prepare(saved.clone(), root.path(), &AtomicBool::new(false)).unwrap();
    image::RgbaImage::from_pixel(4, 4, image::Rgba([0, 255, 0, 255]))
        .save(&file)
        .unwrap();
    let second = prepare(saved.clone(), root.path(), &AtomicBool::new(false)).unwrap();
    assert_ne!(first.textures[0].1.data, second.textures[0].1.data);
    saved.root.assets[0].path = "../outside.png".into();
    // The compiler may reject the registry path before the bounded file reader sees it.
    assert!(prepare(saved, root.path(), &AtomicBool::new(false)).is_err());
}

#[test]
fn effects_without_a_renderer_show_fallback_without_touching_the_active_document() {
    let root = tempfile::tempdir().unwrap();
    let saved = project();
    saved
        .root
        .save_ron(root.path().join("effect.aestra.ron"))
        .unwrap();
    let mut app = crate::asset_browser::tests::browser_app(root.path());
    let before = app.world().resource::<EditorSession>().effect.clone();
    super::super::tests::finish_jobs(&mut app);
    assert_eq!(app.world().resource::<EditorSession>().effect, before);
    let cache = app.world().resource::<ThumbnailCache>();
    assert!(
        cache
            .entries
            .values()
            .any(|e| matches!(&e.preview, Preview::Failed(s) if s.contains("GPU")))
    );
}

// Run explicitly on a native GPU machine. It uses no window, user project edits, or active
// editor state, and exercises the actual render/capture/cleanup path rather than mock pixels.
#[test]
#[ignore = "requires native GPU and shader compilation"]
fn native_gpu_trail_thumbnail_captures_pixels_and_cleans_up() {
    capture_fixture("trail_lab", true);
}

#[test]
#[ignore = "requires native GPU and shader compilation"]
fn native_gpu_mesh_thumbnail_captures_pixels_and_cleans_up() {
    capture_fixture("mesh_material_lab", true);
}

#[test]
#[ignore = "requires native GPU and shader compilation"]
fn native_gpu_prism_thumbnail_fills_the_tile() {
    capture_fixture("prism_bloom", true);
}

#[test]
#[ignore = "requires native GPU and shader compilation"]
fn native_gpu_pixel_pulse_thumbnail_uses_project_palette() {
    capture_fixture("pixel_pulse", false);
}

#[test]
#[ignore = "requires native GPU and shader compilation"]
fn native_gpu_smoke_material_thumbnail_captures_pixels_and_hover_animates() {
    capture_fixture("smoke_material_lab", true);
    capture_fixture("smoke_wake_lab", true);
}

#[test]
#[ignore = "requires native GPU and shader compilation"]
fn native_gpu_fluid_thumbnails_capture_volumes_without_emitters() {
    aestra_fluid::link();
    for name in ["fluid_smoke", "fluid_sparse_plume", "fluid_fire"] {
        capture_fixture(name, true);
    }
}

#[test]
#[ignore = "requires native GPU and shader compilation"]
fn native_gpu_liquid_thumbnails_capture_volumes_and_spray() {
    aestra_fluid::link();
    for name in ["fluid_dam_break", "fluid_waterfall"] {
        capture_fixture(name, true);
    }
}

#[test]
#[ignore = "requires native GPU and shader compilation"]
fn native_gpu_plugin_thumbnail_captures_extension_particles() {
    aestra_example_extension::link();
    capture_fixture("plugin_lab", true);
}

#[test]
#[ignore = "requires native GPU and shader compilation"]
fn native_gpu_project_mesh_uses_project_root_without_thumbnail_overrides() {
    capture_fixture("mesh_material_lab", false);
}

#[test]
#[ignore = "native GPU image test; run explicitly"]
fn native_gpu_sprite_thumbnails_capture_distortion_and_standalone_pixel_materials() {
    capture_fixture("sprite_distortion", true);

    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../sample-project")
        .canonicalize()
        .unwrap();
    let program = aestra_core::material::MaterialProgram::load_ron(
        root.join("materials/pixel_outline.aestra.material.ron"),
    )
    .unwrap();
    let prepared =
        super::super::material::prepare(program, &BTreeMap::new(), &root, &AtomicBool::new(false))
            .unwrap();
    capture_prepared("pixel_outline_material", root, prepared, true);
}

fn capture_fixture(name: &str, private_assets: bool) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(
            if name.starts_with("fluid_")
                || name == "plugin_lab"
                || name == "pixel_pulse"
                || name == "sprite_distortion"
                || name.starts_with("smoke_")
            {
                "../../sample-project"
            } else {
                "../../assets/test"
            },
        )
        .canonicalize()
        .unwrap();
    let prepared = prepare(fixture_project(&root, name), &root, &AtomicBool::new(false)).unwrap();
    capture_prepared(name, root, prepared, private_assets);
}

fn capture_prepared(name: &str, root: PathBuf, mut prepared: Prepared, private_assets: bool) {
    use bevy::{app::PluginsState, ecs::system::RunSystemOnce, window::ExitCondition};
    if !private_assets {
        prepared.meshes.clear();
        prepared.textures.clear();
    }
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins
            .set(bevy::asset::AssetPlugin {
                unapproved_path_mode: bevy::asset::UnapprovedPathMode::Deny,
                ..default()
            })
            .set(WindowPlugin {
                primary_window: None,
                exit_condition: ExitCondition::DontExit,
                ..default()
            })
            .disable::<bevy::log::LogPlugin>()
            .disable::<bevy_winit::WinitPlugin>(),
    )
    .add_plugins(aestra_bevy_render::AestraRenderPlugin)
    .insert_resource(aestra_bevy_render::AestraTextureRoot(Some(root.clone())))
    .init_resource::<ThumbnailCache>();
    register(&mut app);
    if name == "pixel_pulse" {
        app.insert_resource(ProjectEffectCatalog::scan(&root))
            .insert_resource(crate::test_support::session_with_timing_slack())
            .insert_resource(Localizer::new("en-US").unwrap());
        crate::asset_browser::palette_editor::register(&mut app);
    }
    let start = Instant::now();
    while app.plugins_state() != PluginsState::Ready {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "GPU initialization timed out"
        );
        bevy::tasks::tick_global_task_pools_on_main_thread();
        std::thread::sleep(Duration::from_millis(10));
    }
    app.finish();
    app.cleanup();
    let epoch = (
        root,
        ProjectContentVersion {
            generation: 1,
            revision: 0,
        },
    );
    let mut prepared = Some(prepared);
    app.world_mut()
        .run_system_once(
            move |mut commands: Commands,
                  mut images: ResMut<Assets<Image>>,
                  mut cache: ResMut<ThumbnailCache>,
                  mut context: Context| {
                cache.epoch = Some(epoch.clone());
                cache.gpu = Some(GpuJob::start(
                    prepared.take().unwrap(),
                    ProjectSourceId::from_u64(1),
                    epoch.clone(),
                    &mut commands,
                    &mut images,
                    &mut context,
                ));
            },
        )
        .unwrap();
    let (entities, target, textures, meshes) = {
        let job = app
            .world()
            .resource::<ThumbnailCache>()
            .gpu
            .as_ref()
            .unwrap();
        (
            job.spawned_entities(),
            job.target_id(),
            job.textures.iter().map(Handle::id).collect::<Vec<_>>(),
            job.meshes.iter().map(Handle::id).collect::<Vec<_>>(),
        )
    };
    loop {
        app.update();
        let result = app
            .world_mut()
            .run_system_once(
                |mut commands: Commands, mut cache: ResMut<ThumbnailCache>, context: Context| {
                    cache.gpu.as_mut().unwrap().poll(&mut commands, &context)
                },
            )
            .unwrap();
        if let Some(result) = result {
            let bytes = result.unwrap();
            assert_eq!(bytes.len(), (EDGE * EDGE * 4) as usize);
            let colors: BTreeSet<_> = bytes.as_chunks::<4>().0.iter().copied().collect();
            if name == "pixel_pulse" {
                assert!(
                    colors.iter().any(|pixel| {
                        [[240, 190, 80], [248, 70, 146]].into_iter().any(|swatch| {
                            pixel[..3]
                                .iter()
                                .zip(swatch)
                                .all(|(a, b)| a.abs_diff(b) <= 1)
                        })
                    }),
                    "capture must contain an opaque swatch from the project palette: {colors:?}"
                );
                let image = app
                    .world()
                    .resource::<ThumbnailCache>()
                    .gpu
                    .as_ref()
                    .unwrap()
                    .harness
                    .target()
                    .clone();
                crate::asset_browser::palette_editor::tests::verify_rendered_preview(
                    &mut app, image, &bytes,
                );
            } else {
                let required_colors =
                    if matches!(name, "sprite_distortion" | "pixel_outline_material") {
                        1
                    } else {
                        16
                    };
                assert!(
                    colors.len() > required_colors,
                    "capture must contain visible effect shading, not just clear color"
                );
            }
            // The result is rerendered with tighter camera framing, not a magnified tiny bitmap.
            let background = &bytes[..3];
            let mut min = UVec2::splat(EDGE);
            let mut max = UVec2::ZERO;
            for (i, pixel) in bytes.as_chunks::<4>().0.iter().enumerate() {
                if (0..3).any(|c| pixel[c].abs_diff(background[c]) > 3) {
                    let p = UVec2::new(i as u32 % EDGE, i as u32 / EDGE);
                    min = min.min(p);
                    max = max.max(p);
                }
            }
            assert!(
                (max - min).max_element() >= 70,
                "effect should occupy most of the thumbnail: {min:?}..{max:?}"
            );
            let output =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/asset-thumbnail-smoke");
            fs::create_dir_all(&output).unwrap();
            image::RgbaImage::from_raw(EDGE, EDGE, bytes)
                .unwrap()
                .save(output.join(format!(
                    "{name}{}.png",
                    if private_assets { "" } else { "_project_root" }
                )))
                .unwrap();
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    app.world_mut()
        .run_system_once(
            |mut commands: Commands,
             mut images: ResMut<Assets<Image>>,
             mut meshes: ResMut<Assets<Mesh>>,
             mut cache: ResMut<ThumbnailCache>| {
                cache
                    .gpu
                    .take()
                    .unwrap()
                    .cleanup(&mut commands, &mut images, Some(&mut meshes));
            },
        )
        .unwrap();
    assert!(entities.iter().all(|e| app.world().get_entity(*e).is_err()));
    assert!(!app.world().resource::<Assets<Image>>().contains(target));
    assert!(
        meshes
            .iter()
            .all(|id| !app.world().resource::<Assets<Mesh>>().contains(*id))
    );
    assert!(
        textures
            .iter()
            .all(|id| !app.world().resource::<Assets<Image>>().contains(*id))
    );
    if name.starts_with("fluid_") || name.starts_with("smoke_") {
        assert_live_preview_animates(&mut app, name);
    }
}

fn assert_live_preview_animates(app: &mut App, name: &str) {
    use bevy::ecs::system::RunSystemOnce;
    #[derive(Resource)]
    struct Preview(LivePreview);
    let epoch = app
        .world()
        .resource::<ThumbnailCache>()
        .epoch
        .clone()
        .unwrap();
    let prepared = prepare(
        fixture_project(&epoch.0, name),
        &epoch.0,
        &AtomicBool::new(false),
    )
    .unwrap();
    let sample = prepared.players[0].instance.time();
    let mut prepared = Some(prepared);
    app.world_mut()
        .run_system_once(
            move |mut commands: Commands,
                  mut images: ResMut<Assets<Image>>,
                  mut meshes: ResMut<Assets<Mesh>>| {
                let live = LivePreview::start(
                    prepared.take().unwrap(),
                    &epoch,
                    None,
                    &mut commands,
                    &mut images,
                    &mut meshes,
                );
                commands.insert_resource(Preview(live));
            },
        )
        .unwrap();
    let start = Instant::now();
    loop {
        app.update();
        app.world_mut()
            .run_system_once(
                |mut live: ResMut<Preview>,
                 mut players: Query<(
                    &mut PresentedEffect,
                    Option<&EffectRuntimeStatus>,
                    Option<&GpuParticleStatistics>,
                    Option<&GpuStageProgress>,
                )>| {
                    live.0.advance(&mut players, 1.0 / 60.0);
                },
            )
            .unwrap();
        let live = &app.world().resource::<Preview>().0;
        if live.ready {
            break;
        }
        assert!(
            start.elapsed() < TIMEOUT,
            "{name}: hover never became ready"
        );
        for entity in &live.players {
            assert_eq!(
                app.world()
                    .get::<PresentedEffect>(*entity)
                    .unwrap()
                    .instance
                    .time(),
                sample
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    app.update();
    app.world_mut()
        .run_system_once(
            |mut live: ResMut<Preview>,
             mut players: Query<(
                &mut PresentedEffect,
                Option<&EffectRuntimeStatus>,
                Option<&GpuParticleStatistics>,
                Option<&GpuStageProgress>,
            )>| {
                live.0.advance(&mut players, 1.0 / 60.0);
            },
        )
        .unwrap();
    let live = app.world_mut().remove_resource::<Preview>().unwrap().0;
    for entity in &live.players {
        assert!(
            app.world()
                .get::<PresentedEffect>(*entity)
                .unwrap()
                .instance
                .time()
                > sample
        );
    }
    let mut live = Some(live);
    app.world_mut()
        .run_system_once(
            move |mut commands: Commands,
                  mut images: ResMut<Assets<Image>>,
                  mut meshes: ResMut<Assets<Mesh>>| {
                live.take()
                    .unwrap()
                    .cleanup(&mut commands, &mut images, &mut meshes);
            },
        )
        .unwrap();
}
