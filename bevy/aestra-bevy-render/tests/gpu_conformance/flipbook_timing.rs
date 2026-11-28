use super::*;
use aestra_core::{
    AssetDefinition, FlipbookDefinition, FlipbookPlaybackMode, FlipbookTimeSource, RendererInstance,
};
use aestra_gpu::shader::{SPRITE_VERTEX_WESL, compile_wesl};
use aestra_runtime::{FlipbookFrameContext, flipbook_frame_index};

#[test]
fn native_flipbook_frame_boundaries_match_the_cpu_sampler() {
    let instance = wgpu::Instance::default();
    let Ok(adapter) = pollster::block_on(instance.request_adapter(&Default::default())) else {
        assert!(std::env::var_os(REQUIRED_GPU_ENV).is_none());
        eprintln!("Skipping flipbook timing conformance: no adapter");
        return;
    };
    let (device, queue) = pollster::block_on(adapter.request_device(&Default::default())).unwrap();
    let mut asset = EffectAsset::new("Timed flipbook", 2.0);
    let texture = AssetDefinition::texture("Atlas", "atlas.png");
    let mut flipbook = FlipbookDefinition::grid("Uneven holds", texture.id, 3, 1, 8.0);
    flipbook.frame_durations = vec![0.25, 0.125, 0.5];
    let mut emitter = Emitter::basic_sprite("Sprite", 2.0);
    emitter.renderers = vec![RendererInstance::flipbook(
        asset.materials[0].id,
        flipbook.id,
    )];
    asset.assets.push(texture);
    asset.flipbooks.push(flipbook);
    asset.emitters.push(emitter);
    let effect = compile_effect(asset);
    let artifact = GpuEffectArtifact::from_instance(&EffectInstance::new(effect.clone())).unwrap();
    let mut source = SPRITE_VERTEX_WESL
        .replace(
            "@group(1) @binding(3) var<storage, read> globals: RenderGlobals;",
            "var<private> globals: RenderGlobals;",
        )
        .replace(
            "@group(1) @binding(0) var<storage, read> renderers: array<Renderer>;",
            "@group(0) @binding(1) var<storage, read> renderers: array<Renderer>;",
        );
    source.push_str(&format!(
        r#"
@group(0) @binding(0) var<storage, read_write> output: array<u32>;
@group(0) @binding(2) var<storage, read> samples: array<f32>;
@compute @workgroup_size(1)
fn sample_frames(@builtin(global_invocation_id) id: vec3<u32>) {{
    let n = arrayLength(&samples);
    let t = samples[id.x % n];
    let flags = id.x / n;
    var renderer = renderers[0];
    renderer.playback_mode = flags / 8u;
    renderer.flipbook_flags = (renderer.flipbook_flags & 8u) | (flags & 7u);
    globals.time = t;
    globals.seed = {}u;
    output[id.x] = flipbook_frame(renderer, t, 7u);
}}
"#,
        fold_seed(TEST_SEED)
    ));
    let shader =
        compile_wesl("package::flipbook_timing_test", &source, &["sample_frames"]).unwrap();
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: None,
        source: wgpu::ShaderSource::Wgsl(shader.wgsl.into()),
    });
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: None,
        layout: None,
        module: &module,
        entry_point: Some("sample_frames"),
        compilation_options: Default::default(),
        cache: None,
    });
    let times = [
        0.0,
        0.25_f32.next_down(),
        0.25,
        0.375,
        0.5,
        0.625,
        0.875,
        1.0,
        1.625,
        1.75_f32.next_down(),
        1.75,
        1.75_f32.next_up(),
    ];
    let upload = |contents: &[u8]| {
        device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: None,
            contents,
            usage: wgpu::BufferUsages::STORAGE,
        })
    };
    let renderers = upload(&encode(&artifact.renderers).unwrap());
    let samples = upload(&encode(&times.to_vec()).unwrap());
    let count = times.len() * 24;
    let output = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: (count * 4) as u64,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: output.size(),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[
            binding(0, &output),
            binding(1, &renderers),
            binding(2, &samples),
        ],
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    {
        let mut pass = encoder.begin_compute_pass(&Default::default());
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(count as u32, 1, 1);
    }
    encoder.copy_buffer_to_buffer(&output, 0, &readback, 0, output.size());
    let submission = queue.submit([encoder.finish()]);
    let (sender, receiver) = mpsc::channel();
    readback
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |result| {
            let _ = sender.send(result);
        });
    device
        .poll(wgpu::PollType::Wait {
            submission_index: Some(submission),
            timeout: Some(GPU_SUBMISSION_TIMEOUT),
        })
        .unwrap();
    receiver
        .recv_timeout(GPU_MAP_CALLBACK_TIMEOUT)
        .unwrap()
        .unwrap();
    let bytes = readback.slice(..).get_mapped_range().unwrap();
    let mut flipbook = effect.flipbooks[0].clone();
    for (index, &bytes) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let flags = index / times.len();
        let time = times[index % times.len()];
        flipbook.looping = flags & 4 != 0;
        let context = FlipbookFrameContext {
            time_source: if flags & 1 != 0 {
                FlipbookTimeSource::EffectTime
            } else {
                FlipbookTimeSource::ParticleAge
            },
            playback: [
                FlipbookPlaybackMode::Forward,
                FlipbookPlaybackMode::Reverse,
                FlipbookPlaybackMode::PingPong,
            ][flags / 8],
            random_start: flags & 2 != 0,
            effect_time: time,
            normalized_age: time,
            particle_index: 7,
            seed: TEST_SEED,
        };
        assert_eq!(
            u32::from_le_bytes(bytes) as usize,
            flipbook_frame_index(&flipbook, context),
            "{context:?}, looping={}",
            flipbook.looping,
        );
    }
}
