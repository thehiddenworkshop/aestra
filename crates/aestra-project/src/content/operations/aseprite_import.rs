//! Import an Aseprite sheet as a self-contained project flipbook effect.
use super::*;
use aestra_core::{
    AssetDefinition, AssetId, BlendMode, ColorKey, Curve, CurveKey, EffectAsset, EffectDimension,
    EffectPlaybackMode, Emitter, EmitterShape, FlipbookDefinition, FlipbookTimeSource, Gradient,
    MaterialDefinition, ModuleInstance, RendererInstance, RendererProperties, ScalarRange, UvRect,
};
use image::{GenericImage, ImageFormat, ImageReader, Limits, RgbaImage};
use serde::{
    Deserialize, Deserializer,
    de::{MapAccess, SeqAccess, Visitor},
};
use std::io::{BufReader, Read, Write};
use std::ops::RangeInclusive;

const ATLAS_NAME: &str = "atlas.png";
const MAX_EDGE: u32 = 4096;
const MAX_JSON_BYTES: u64 = 4 * 1024 * 1024;
const MAX_PNG_BYTES: u64 = 80 * 1024 * 1024;

#[derive(Deserialize)]
struct Sheet {
    #[serde(deserialize_with = "deserialize_frames")]
    frames: Vec<Frame>,
    meta: Meta,
}

#[derive(Deserialize)]
struct Meta {
    image: String,
    size: Size,
    // Decode tag fields only for tag import. The whole-sheet workflow accepts
    // exports with arbitrary extra metadata.
    #[serde(default, rename = "frameTags")]
    frame_tags: serde_json::Value,
}

#[derive(Deserialize)]
struct Tag {
    name: String,
    from: usize,
    to: usize,
    direction: Direction,
    #[serde(default, deserialize_with = "deserialize_repeat")]
    repeat: u16,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Direction {
    Forward,
    Reverse,
    #[serde(rename = "pingpong")]
    PingPong,
    #[serde(rename = "pingpong_reverse")]
    PingPongReverse,
}

fn deserialize_repeat<'de, D: Deserializer<'de>>(reader: D) -> Result<u16, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Repeat {
        Text(String),
        Number(u16),
    }
    match Repeat::deserialize(reader)? {
        Repeat::Text(text) => text.parse().map_err(serde::de::Error::custom),
        Repeat::Number(number) => Ok(number),
    }
}

struct Animation {
    name: String,
    filename: String,
    indices: Vec<usize>,
    playback: EffectPlaybackMode,
}

#[derive(Clone, Copy)]
enum ImportScope {
    Sheet,
    Tags,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
struct Size {
    w: u32,
    h: u32,
}

#[derive(Deserialize)]
struct Rect {
    x: u32,
    y: u32,
    #[serde(flatten)]
    size: Size,
}

impl Rect {
    fn fits(&self, bounds: Size) -> bool {
        self.size.w > 0
            && self.size.h > 0
            && self.size.w <= bounds.w.saturating_sub(self.x)
            && self.size.h <= bounds.h.saturating_sub(self.y)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Frame {
    frame: Rect,
    rotated: bool,
    sprite_source_size: Rect,
    source_size: Size,
    duration: u32,
}

fn deserialize_frames<'de, D: Deserializer<'de>>(reader: D) -> Result<Vec<Frame>, D::Error> {
    struct Frames;
    impl<'de> Visitor<'de> for Frames {
        type Value = Vec<Frame>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an Aseprite frame array or hash")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut frames = Vec::new();
            while let Some(frame) = seq.next_element()? {
                frames.push(frame);
            }
            Ok(frames)
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            // Aseprite writes hash entries in timeline order. Keep that order even
            // when the filenames would sort differently (e.g. frame 2 and frame 10).
            let mut frames = Vec::new();
            while let Some((_, frame)) = map.next_entry::<serde::de::IgnoredAny, Frame>()? {
                frames.push(frame);
            }
            Ok(frames)
        }
    }
    reader.deserialize_any(Frames)
}

impl ProjectContent {
    /// Imports a PNG + JSON sheet into a new folder with the authored frame holds.
    pub fn import_aseprite_sheet(
        &self,
        parent: ProjectSourceId,
        json: &Path,
        max_playback_frames: usize,
    ) -> Result<PathBuf, OperationError> {
        let mut paths =
            self.import_aseprite(parent, json, max_playback_frames, ImportScope::Sheet)?;
        Ok(paths.remove(0))
    }

    /// Imports each exported frame tag as an independent effect. Paths are
    /// returned in export order and all effects reference the same packed atlas.
    pub fn import_aseprite_tags(
        &self,
        parent: ProjectSourceId,
        json: &Path,
        max_playback_frames: usize,
    ) -> Result<Vec<PathBuf>, OperationError> {
        self.import_aseprite(parent, json, max_playback_frames, ImportScope::Tags)
    }

    fn import_aseprite(
        &self,
        parent: ProjectSourceId,
        json: &Path,
        max_playback_frames: usize,
        scope: ImportScope,
    ) -> Result<Vec<PathBuf>, OperationError> {
        let name = json
            .file_stem()
            .and_then(|stem| stem.to_str())
            .filter(|stem| valid_name(stem))
            .ok_or_else(|| blocked("Choose an Aseprite JSON export with a portable filename"))?;
        let plan = self.plan_operation(OperationRequest::CreateFolder {
            parent,
            name: name.into(),
        })?;
        let texture_path = plan
            .destination
            .strip_prefix(&plan.root)
            .map_err(|_| blocked("Destination is outside the project"))?
            .join(ATLAS_NAME);
        let texture_path = texture_path
            .to_str()
            .ok_or_else(|| blocked("Destination must have a UTF-8 path"))?
            .replace('\\', "/");

        let mut metadata = Vec::new();
        open_regular_file(json, MAX_JSON_BYTES)?
            .take(MAX_JSON_BYTES + 1)
            .read_to_end(&mut metadata)?;
        if metadata.len() as u64 > MAX_JSON_BYTES {
            return Err(blocked("Aseprite JSON exceeds 4 MiB"));
        }
        let sheet: Sheet = serde_json::from_slice(&metadata)
            .map_err(|error| blocked(&format!("Invalid Aseprite JSON: {error}")))?;
        let animations = match scope {
            ImportScope::Sheet => vec![sheet.animation(
                name.into(),
                format!("{name}.aestra.ron"),
                0..=sheet.frames.len().saturating_sub(1),
                Direction::Forward,
                0,
                max_playback_frames,
            )?],
            ImportScope::Tags => sheet.tag_animations(max_playback_frames)?,
        };
        let png = sheet.read_png(json)?;
        let (atlas, frames) = sheet.pack(&png)?;

        // Keep incomplete imports out of the project scanner and file watcher.
        let staging_parent = plan.root.join(".aestra");
        checked_parent(&plan.root, &plan.root)?;
        match fs::create_dir(&staging_parent) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        checked_parent(&plan.root, &staging_parent)?;
        let staging = tempfile::Builder::new()
            .prefix("aseprite-import-")
            .tempdir_in(staging_parent)?;
        let mut atlas_file = fs::File::create(staging.path().join(ATLAS_NAME))?;
        image::ImageEncoder::write_image(
            image::codecs::png::PngEncoder::new(&mut atlas_file),
            atlas.as_raw(),
            atlas.width(),
            atlas.height(),
            image::ExtendedColorType::Rgba8,
        )
        .map_err(|error| OperationError::Io(error.to_string()))?;
        atlas_file.sync_all()?;
        drop(atlas_file);
        let mut paths = Vec::with_capacity(animations.len());
        for animation in animations {
            let effect = playback_effect(
                &animation.name,
                texture_path.clone(),
                animation
                    .indices
                    .iter()
                    .map(|&index| frames[index])
                    .collect(),
                animation
                    .indices
                    .iter()
                    .map(|&index| sheet.frames[index].duration as f32 / 1000.0)
                    .collect(),
                animation.playback,
            )?;
            effect
                .validate()
                .map_err(|report| blocked(&format!("Invalid imported flipbook: {report}")))?;
            let effect_bytes = effect
                .to_pretty_ron()
                .map_err(|error| blocked(&error.to_string()))?;
            let mut effect_file = fs::File::create(staging.path().join(&animation.filename))?;
            effect_file.write_all(effect_bytes.as_bytes())?;
            effect_file.sync_all()?;
            paths.push(plan.destination.join(animation.filename));
        }

        transaction::ensure_idle(&plan.root)?;
        checked_parent(&plan.root, &plan.parent)?;
        vacant(&plan.parent, &plan.destination)?;
        rename::rename_exclusive(staging.path(), &plan.destination)?;
        let _ = staging.keep();
        Ok(paths)
    }
}

fn open_regular_file(path: &Path, max_bytes: u64) -> Result<fs::File, OperationError> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| OperationError::Io(format!("{}: {error}", path.display())))?;
    if !metadata.is_file() || super::super::source_tree::is_link(&metadata) {
        return Err(blocked("Aseprite exports must be regular files"));
    }
    if metadata.len() > max_bytes {
        return Err(blocked(&format!(
            "{} exceeds {} MiB",
            path.display(),
            max_bytes / (1024 * 1024)
        )));
    }
    Ok(fs::File::open(path)?)
}

impl Sheet {
    fn tag_animations(&self, limit: usize) -> Result<Vec<Animation>, OperationError> {
        let missing_tags = || blocked("Export the full Aseprite sheet with Tags metadata enabled");
        if self.meta.frame_tags.is_null() {
            return Err(missing_tags());
        }
        let tags = Vec::<Tag>::deserialize(&self.meta.frame_tags)
            .map_err(|error| blocked(&format!("Invalid Aseprite tags: {error}")))?;
        if tags.is_empty() {
            return Err(missing_tags());
        }
        tags.into_iter()
            .enumerate()
            .map(|(index, tag)| {
                if tag.name.trim().is_empty() {
                    return Err(blocked("Aseprite tags must have a name"));
                }
                // Tag names are labels, so duplicates and path punctuation are
                // allowed. Numbered stems make each generated filename unique.
                let stem: String = tag
                    .name
                    .chars()
                    .take(48)
                    .map(|character| {
                        if character.is_alphanumeric() || matches!(character, ' ' | '_' | '-') {
                            character
                        } else {
                            '-'
                        }
                    })
                    .collect();
                let filename = format!("{:02} - {}.aestra.ron", index + 1, stem.trim());
                self.animation(
                    tag.name,
                    filename,
                    tag.from..=tag.to,
                    tag.direction,
                    tag.repeat,
                    limit,
                )
            })
            .collect()
    }

    fn animation(
        &self,
        name: String,
        filename: String,
        range: RangeInclusive<usize>,
        direction: Direction,
        repeat: u16,
        limit: usize,
    ) -> Result<Animation, OperationError> {
        let frames = self
            .frames
            .get(range.clone())
            .filter(|frames| !frames.is_empty())
            .ok_or_else(|| blocked(&format!("Animation {name:?} has an invalid frame range")))?;
        if frames.iter().any(|frame| frame.duration == 0) {
            return Err(blocked("Aseprite needs frames with positive durations"));
        }
        let looping = repeat == 0;
        let starts_reversed = matches!(direction, Direction::Reverse | Direction::PingPongReverse);
        let pingpong = frames.len() > 1
            && matches!(direction, Direction::PingPong | Direction::PingPongReverse);
        let traversals = if looping && pingpong {
            2
        } else {
            repeat.max(1)
        };
        let mut indices = Vec::new();
        for leg in 0..traversals {
            let reverse = starts_reversed ^ (pingpong && leg % 2 != 0);
            // Skip the turnaround already played by the previous leg. For a
            // loop, the next cycle supplies the last leg's closing frame.
            let start = usize::from(pingpong && leg != 0);
            let end = frames.len() - usize::from(looping && start != 0);
            for offset in start..end {
                let index = if reverse {
                    frames.len() - 1 - offset
                } else {
                    offset
                };
                if indices.len() == limit {
                    return Err(blocked(&format!(
                        "Animation {name:?} exceeds the {limit}-entry flipbook limit. Reduce frames or repeats."
                    )));
                }
                indices.push(range.start() + index);
            }
        }
        Ok(Animation {
            name,
            filename,
            indices,
            playback: if looping {
                EffectPlaybackMode::LoopRestart
            } else {
                EffectPlaybackMode::Once
            },
        })
    }

    fn read_png(&self, json: &Path) -> Result<RgbaImage, OperationError> {
        if !valid_name(&self.meta.image) || !self.meta.image.to_ascii_lowercase().ends_with(".png")
        {
            return Err(blocked("Aseprite JSON must name a PNG in the same folder"));
        }
        let png = json.with_file_name(&self.meta.image);
        let file = open_regular_file(&png, MAX_PNG_BYTES)?;
        let mut reader = ImageReader::with_format(BufReader::new(file), ImageFormat::Png);
        let mut limits = Limits::default();
        limits.max_image_width = Some(MAX_EDGE);
        limits.max_image_height = Some(MAX_EDGE);
        reader.limits(limits);
        let image = reader
            .decode()
            .map_err(|error| blocked(&format!("Could not decode Aseprite PNG: {error}")))?;
        if (image.width(), image.height()) != (self.meta.size.w, self.meta.size.h) {
            return Err(blocked("Aseprite JSON sheet size does not match the PNG"));
        }
        Ok(image.into_rgba8())
    }

    fn pack(&self, png: &RgbaImage) -> Result<(RgbaImage, Vec<UvRect>), OperationError> {
        let canvas = self.frames[0].source_size;
        let edge = canvas.w.max(canvas.h);
        // Square renderer quads need square tiles. Center the original canvas and
        // leave a transparent texel around each tile to prevent atlas bleeding.
        let tile = edge.saturating_add(2);
        let count = self.frames.len() as u32;
        let columns = (count - 1).isqrt() + 1;
        let width = columns.saturating_mul(tile);
        let height = count.div_ceil(columns).saturating_mul(tile);
        if width > MAX_EDGE || height > MAX_EDGE {
            return Err(blocked(
                "Repacked Aseprite atlas exceeds 4096 pixels on an axis",
            ));
        }
        for (index, frame) in self.frames.iter().enumerate() {
            if frame.rotated {
                return Err(blocked("Export the Aseprite sheet without rotated frames"));
            }
            if frame.source_size != canvas
                || frame.frame.size != frame.sprite_source_size.size
                || !frame.frame.fits(self.meta.size)
                || !frame.sprite_source_size.fits(canvas)
            {
                return Err(blocked(&format!(
                    "Aseprite frame {} has invalid bounds or a different canvas size",
                    index + 1
                )));
            }
        }

        let mut output = RgbaImage::new(width, height);
        let mut frames = Vec::new();
        for (index, frame) in self.frames.iter().enumerate() {
            let index = index as u32;
            let x = (index % columns) * tile + 1;
            let y = (index / columns) * tile + 1;
            let rect = &frame.frame;
            let crop = image::imageops::crop_imm(png, rect.x, rect.y, rect.size.w, rect.size.h);
            output
                .copy_from(
                    &crop.to_image(),
                    x + (edge - canvas.w) / 2 + frame.sprite_source_size.x,
                    y + (edge - canvas.h) / 2 + frame.sprite_source_size.y,
                )
                .map_err(|error| blocked(&error.to_string()))?;
            let uv = UvRect {
                min: [x as f32 / width as f32, y as f32 / height as f32],
                max: [
                    (x + edge) as f32 / width as f32,
                    (y + edge) as f32 / height as f32,
                ],
            };
            frames.push(uv);
        }
        Ok((output, frames))
    }
}

fn playback_effect(
    name: &str,
    path: String,
    frames: Vec<UvRect>,
    frame_durations: Vec<f32>,
    playback: EffectPlaybackMode,
) -> Result<EffectAsset, OperationError> {
    let texture = AssetDefinition::texture("Aseprite Atlas", path);
    let mut flipbook = FlipbookDefinition {
        id: AssetId::new(),
        name: "Aseprite Frames".into(),
        texture: texture.id,
        frames,
        frame_rate: 1.0,
        frame_durations,
        looping: false,
    };
    let duration = flipbook
        .frame_end_times()
        .and_then(|ends| ends.last().copied())
        .ok_or_else(|| {
            blocked(&format!(
                "Animation {name:?} has unrepresentable frame holds"
            ))
        })?;
    flipbook.frame_rate = flipbook.frames.len() as f32 / duration;
    let mut effect = EffectAsset::new(name, duration);
    effect.playback_mode = playback;
    effect.metadata.insert(
        EffectDimension::METADATA_KEY.into(),
        EffectDimension::TwoD.metadata_value().into(),
    );
    let material = MaterialDefinition::sprite("Aseprite Sprite", BlendMode::Alpha, 0.0);
    let mut renderer = RendererInstance::flipbook(material.id, flipbook.id);
    if let RendererProperties::Flipbook { time_source, .. } = &mut renderer.properties {
        *time_source = FlipbookTimeSource::EffectTime;
    }
    let mut emitter = Emitter::basic_sprite("Aseprite Sprite", duration);
    emitter.max_particles = 1;
    emitter.renderers = vec![renderer];
    emitter.modules = vec![
        ModuleInstance::emission(0.0, 1),
        ModuleInstance::shape(EmitterShape::Point),
        ModuleInstance::initialize(
            ScalarRange::new(duration, duration),
            ScalarRange::new(0.0, 0.0),
            [0.0, 1.0, 0.0],
            0.0,
            ScalarRange::new(0.0, 0.0),
        ),
        ModuleInstance::motion([0.0; 3], 0.0, 0.0),
        ModuleInstance::appearance(
            Curve::new(vec![CurveKey::new(0.0, 1.0)]),
            Curve::new(vec![CurveKey::new(0.0, 1.0)]),
            Gradient::new(vec![ColorKey::new(0.0, [1.0; 4])]),
        ),
    ];
    effect.assets.push(texture);
    effect.flipbooks.push(flipbook);
    effect.materials.push(material);
    effect.emitters.push(emitter);
    Ok(effect)
}

#[cfg(test)]
#[path = "../tests/operations_aseprite_import.rs"]
mod tests;
