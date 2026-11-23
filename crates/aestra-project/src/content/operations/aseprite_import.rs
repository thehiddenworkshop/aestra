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
    /// Imports a PNG + JSON sheet into a new folder. Repeated UV entries preserve
    /// the authored millisecond timing within the host's flipbook frame budget.
    pub fn import_aseprite_sheet(
        &self,
        parent: ProjectSourceId,
        json: &Path,
        max_playback_frames: usize,
    ) -> Result<PathBuf, OperationError> {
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
        let rate = sheet.playback_rate(max_playback_frames)?;
        let png = sheet.read_png(json)?;
        let (atlas, frames) = sheet.pack(&png, rate)?;
        let effect = playback_effect(name, texture_path, frames, rate);
        effect
            .validate()
            .map_err(|report| blocked(&format!("Invalid imported flipbook: {report}")))?;
        let effect_bytes = effect
            .to_pretty_ron()
            .map_err(|error| blocked(&error.to_string()))?;

        let filename = format!("{name}.aestra.ron");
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
        let mut effect_file = fs::File::create(staging.path().join(&filename))?;
        effect_file.write_all(effect_bytes.as_bytes())?;
        effect_file.sync_all()?;
        drop(effect_file);

        transaction::ensure_idle(&plan.root)?;
        checked_parent(&plan.root, &plan.parent)?;
        vacant(&plan.parent, &plan.destination)?;
        rename::rename_exclusive(staging.path(), &plan.destination)?;
        let _ = staging.keep();
        Ok(plan.destination.join(filename))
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
    // Largest uniform sample period that divides every hold exactly.
    fn playback_rate(&self, limit: usize) -> Result<u32, OperationError> {
        if self.frames.is_empty() || self.frames.iter().any(|frame| frame.duration == 0) {
            return Err(blocked("Aseprite needs frames with positive durations"));
        }
        let period = self
            .frames
            .iter()
            .map(|frame| frame.duration)
            .reduce(gcd)
            .unwrap();
        let count = self
            .frames
            .iter()
            .map(|frame| u64::from(frame.duration / period))
            .sum::<u64>();
        if count > limit as u64 {
            return Err(blocked(&format!(
                "Exact timing requires {count} flipbook entries (limit {limit}). Export fewer frames or use frame durations with a common step."
            )));
        }
        Ok(period)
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

    fn pack(
        &self,
        png: &RgbaImage,
        period: u32,
    ) -> Result<(RgbaImage, Vec<UvRect>), OperationError> {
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
            frames.extend(std::iter::repeat_n(uv, (frame.duration / period) as usize));
        }
        Ok((output, frames))
    }
}

fn gcd(mut left: u32, mut right: u32) -> u32 {
    while right != 0 {
        (left, right) = (right, left % right);
    }
    left
}

fn playback_effect(name: &str, path: String, frames: Vec<UvRect>, period_ms: u32) -> EffectAsset {
    let frame_rate = 1000.0 / period_ms as f32;
    let duration = frames.len() as f32 / frame_rate;
    let mut effect = EffectAsset::new(name, duration);
    effect.playback_mode = EffectPlaybackMode::LoopRestart;
    effect.metadata.insert(
        EffectDimension::METADATA_KEY.into(),
        EffectDimension::TwoD.metadata_value().into(),
    );
    let texture = AssetDefinition::texture("Aseprite Atlas", path);
    let flipbook = FlipbookDefinition {
        id: AssetId::new(),
        name: "Aseprite Frames".into(),
        texture: texture.id,
        frames,
        frame_rate,
        looping: false,
    };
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
    effect
}

#[cfg(test)]
#[path = "../tests/operations_aseprite_import.rs"]
mod tests;
