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
    "sourceSize": {"w":3,"h":1}, "duration": 180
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
        let period = sheet.playback_rate(64).unwrap();
        assert_eq!(period, 90);
        let (atlas, frames) = sheet.pack(&png(), period).unwrap();
        assert_eq!(atlas.dimensions(), (10, 5));
        assert_eq!(atlas.get_pixel(2, 2).0, [255, 0, 0, 255]);
        assert_eq!(atlas.get_pixel(8, 2).0, [0, 224, 0, 160]);
        assert_eq!(atlas.get_pixel(1, 2).0, [0; 4]);
        assert_eq!(atlas.get_pixel(5, 2).0, [0; 4]);
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0].min, [0.1, 0.2]);
        assert_ne!(frames[0], frames[1]);
        assert_eq!(frames[1], frames[2]);
        let effect = playback_effect("Hero", "hero/atlas.png".into(), frames, period);
        assert_eq!(effect.dimension(), EffectDimension::TwoD);
        assert!((effect.duration - 0.270).abs() < 1e-6);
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
        (source.clone(), 2, "requires 3 flipbook entries"),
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
