use super::*;

const FIRST: &str = r#"{
    "frame": {"x":0,"y":0,"w":1,"h":1},
    "rotated": false, "trimmed": true,
    "spriteSourceSize": {"x":1,"y":0,"w":1,"h":1},
    "sourceSize": {"w":3,"h":1}, "duration": 90
}"#;
const SECOND: &str = r#"{
    "frame": {"x":1,"y":0,"w":1,"h":1},
    "rotated": false, "trimmed": true,
    "spriteSourceSize": {"x":2,"y":0,"w":1,"h":1},
    "sourceSize": {"w":3,"h":1}, "duration": 181
}"#;

fn json(frames: &str) -> String {
    format!(r#"{{"frames":{frames},"meta":{{"image":"sheet.png","size":{{"w":2,"h":1}}}}}}"#)
}

fn png() -> RgbaImage {
    RgbaImage::from_raw(2, 1, vec![255, 0, 0, 255, 0, 224, 0, 160]).unwrap()
}

#[test]
fn array_and_hash_keep_export_order_trim_offsets_alpha_and_timing() {
    for frames in [
        format!("[{FIRST},{SECOND}]"),
        format!(r#"{{"hero 2":{FIRST},"hero 10":{SECOND}}}"#),
    ] {
        let sheet: Sheet = serde_json::from_str(&json(&frames)).unwrap();
        let animation = sheet
            .animation(
                "Hero".into(),
                "hero.aestra.ron".into(),
                0..=1,
                Direction::Forward,
                0,
                2,
            )
            .unwrap();
        let (atlas, tiles) = sheet.pack(&png()).unwrap();
        let frames: Vec<_> = animation
            .indices
            .iter()
            .map(|&index| tiles[index])
            .collect();
        assert_eq!(atlas.dimensions(), (10, 5));
        assert_eq!(atlas.get_pixel(2, 2).0, [255, 0, 0, 255]);
        assert_eq!(atlas.get_pixel(8, 2).0, [0, 224, 0, 160]);
        assert_eq!(atlas.get_pixel(1, 2).0, [0; 4]);
        assert_eq!(atlas.get_pixel(5, 2).0, [0; 4]);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].min, [0.1, 0.2]);
        assert_ne!(frames[0], frames[1]);
        let effect = playback_effect(
            "Hero",
            "hero/atlas.png".into(),
            frames,
            animation
                .indices
                .iter()
                .map(|&index| sheet.frames[index].duration as f32 / 1000.0)
                .collect(),
            animation.playback,
        )
        .unwrap();
        assert_eq!(effect.dimension(), EffectDimension::TwoD);
        assert_eq!(effect.flipbooks[0].frame_durations, [0.090, 0.181]);
        assert!((effect.duration - 0.271).abs() < 1e-6);
        assert_eq!(effect.playback_mode, EffectPlaybackMode::LoopRestart);
        effect.validate().unwrap();
    }
}

#[cfg(any(windows, target_os = "linux"))]
#[test]
fn import_publishes_discoverable_effect_and_png_without_overwrite_or_partial_results() {
    let input = tempfile::tempdir().unwrap();
    let export = input.path().join("hero.json");
    let source = json(&format!("[{FIRST},{SECOND}]"));
    png().save(input.path().join("sheet.png")).unwrap();

    let root = tempfile::tempdir().unwrap();
    let folder = root.path().join("effects");
    fs::create_dir(&folder).unwrap();
    let content = ProjectContent::scan(root.path());
    let parent = content
        .source_tree()
        .at_relative_path(Path::new("effects"))
        .unwrap()
        .id;
    for (invalid, limit, error) in [
        (
            source.replace("sheet.png", "../sheet.png"),
            64,
            "same folder",
        ),
        (
            source.replace("sheet.png", "missing.png"),
            64,
            "missing.png",
        ),
        (source.replace(r#""w":2"#, r#""w":3"#), 64, "does not match"),
        (
            source.replace(r#""x":1,"y":0,"w":1"#, r#""x":99,"y":0,"w":1"#),
            64,
            "invalid bounds",
        ),
        (
            source.replace(r#""rotated": false"#, r#""rotated": true"#),
            64,
            "without rotated frames",
        ),
        (source.clone(), 1, "1-entry flipbook limit"),
    ] {
        fs::write(&export, invalid).unwrap();
        let failure = content
            .import_aseprite_sheet(parent, &export, limit)
            .unwrap_err();
        assert!(failure.to_string().contains(error), "{failure}");
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 0);
    }

    fs::write(&export, source).unwrap();
    let effect_path = content.import_aseprite_sheet(parent, &export, 64).unwrap();
    let bytes = fs::read(&effect_path).unwrap();
    let effect = EffectAsset::load_ron(&effect_path).unwrap();
    assert_eq!(effect.assets[0].path, "effects/hero/atlas.png");
    assert!(root.path().join(&effect.assets[0].path).is_file());
    let fresh = ProjectContent::scan(root.path());
    assert!(
        fresh
            .unique_source_for_asset(crate::ProjectAssetId::Effect(effect.id))
            .is_ok()
    );
    let other_input = tempfile::tempdir().unwrap();
    let case_collision = other_input.path().join("HERO.json");
    fs::copy(&export, &case_collision).unwrap();
    let failure = content
        .import_aseprite_sheet(parent, &case_collision, 64)
        .unwrap_err();
    assert!(failure.to_string().contains("Destination already exists"));
    assert_eq!(fs::read(&effect_path).unwrap(), bytes);
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
}

fn with_tags(frames: &str, tags: &str) -> String {
    let mut metadata = json(frames);
    // Insert the exported metadata field without deserializing and reordering
    // the frame hash.
    let end_of_meta = metadata.len() - 2;
    metadata.insert_str(end_of_meta, &format!(r#","frameTags":{tags}"#));
    metadata
}

#[test]
fn tag_playback_preserves_source_holds_and_avoids_duplicate_turnarounds() {
    let tags = r#"[
        {"name":"Forward","from":1,"to":2,"direction":"forward"},
        {"name":"Reverse","from":1,"to":2,"direction":"reverse","repeat":"1"},
        {"name":"Ping-pong","from":0,"to":2,"direction":"pingpong"},
        {"name":"Reverse ping-pong","from":0,"to":2,"direction":"pingpong_reverse","repeat":"2"},
        {"name":"Single traversal","from":0,"to":2,"direction":"pingpong","repeat":"1"},
        {"name":"Single frame","from":0,"to":0,"direction":"pingpong","repeat":2}
    ]"#;
    let frames = format!("[{FIRST},{SECOND},{FIRST}]");
    let sheet: Sheet = serde_json::from_str(&with_tags(&frames, tags)).unwrap();
    let clips = sheet.tag_animations(64).unwrap();
    let expected: &[(&[usize], EffectPlaybackMode)] = &[
        (&[1, 2], EffectPlaybackMode::LoopRestart),
        (&[2, 1], EffectPlaybackMode::Once),
        (&[0, 1, 2, 1], EffectPlaybackMode::LoopRestart),
        (&[2, 1, 0, 1, 2], EffectPlaybackMode::Once),
        (&[0, 1, 2], EffectPlaybackMode::Once),
        (&[0, 0], EffectPlaybackMode::Once),
    ];
    assert_eq!(clips.len(), expected.len());
    for (clip, &(indices, playback)) in clips.iter().zip(expected) {
        assert_eq!(clip.indices, indices, "{}", clip.name);
        assert_eq!(clip.playback, playback, "{}", clip.name);
    }
}

#[cfg(any(windows, target_os = "linux"))]
#[test]
fn each_tag_has_an_independent_budget_and_all_effects_share_one_published_atlas() {
    let input = tempfile::tempdir().unwrap();
    let export = input.path().join("hero.json");
    png().save(input.path().join("sheet.png")).unwrap();
    let root = tempfile::tempdir().unwrap();
    let content = ProjectContent::scan(root.path());
    let parent = content.source_tree().root();
    let frames = format!(r#"{{"hero 2":{FIRST},"hero 10":{SECOND},"hero 20":{FIRST}}}"#);
    let tags = r#"[
        {"name":"Idle / Flash","from":0,"to":0,"direction":"forward"},
        {"name":"Idle / Flash","from":1,"to":1,"direction":"forward","repeat":"2"}
    ]"#;
    for (data, expected) in [
        (json(&frames), "Tags metadata"),
        (
            with_tags(&frames, &tags.replace(r#""to":1"#, r#""to":3"#)),
            "invalid frame range",
        ),
        (
            with_tags(
                &frames,
                &tags.replace(r#""repeat":"2""#, r#""repeat":"65535""#),
            ),
            "2-entry flipbook limit",
        ),
    ] {
        fs::write(&export, data).unwrap();
        let error = content
            .import_aseprite_tags(parent, &export, 2)
            .unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
        assert!(!root.path().join("hero").exists());
    }
    fs::write(&export, with_tags(&frames, tags)).unwrap();
    assert!(content.import_aseprite_sheet(parent, &export, 2).is_err());
    let paths = content.import_aseprite_tags(parent, &export, 2).unwrap();
    assert_eq!(paths.len(), 2);
    assert_eq!(fs::read_dir(root.path().join("hero")).unwrap().count(), 3);
    let first = EffectAsset::load_ron(&paths[0]).unwrap();
    let second = EffectAsset::load_ron(&paths[1]).unwrap();
    assert_ne!(first.id, second.id);
    assert_eq!(first.name, "Idle / Flash");
    assert_eq!(first.name, second.name);
    assert_eq!(first.assets[0].path, "hero/atlas.png");
    assert_eq!(first.assets[0].path, second.assets[0].path);
    assert_ne!(first.flipbooks[0].frames[0], second.flipbooks[0].frames[0]);
    assert_eq!(second.flipbooks[0].frames.len(), 2);
    assert_eq!(second.playback_mode, EffectPlaybackMode::Once);
    assert_eq!(second.flipbooks[0].frame_durations, [0.181, 0.181]);
    assert!((second.duration - 0.362).abs() < 1e-6);
    let fresh = ProjectContent::scan(root.path());
    for effect in [first, second] {
        assert!(
            fresh
                .unique_source_for_asset(crate::ProjectAssetId::Effect(effect.id))
                .is_ok()
        );
    }
}
