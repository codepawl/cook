use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use napi::Result;
use wgpu::util::DeviceExt;

use crate::host::device::{failure, layout_entry, storage_entry};
use crate::host::film::{image_workgroups, read_accumulation};
use crate::host::session::{compile_compute_pipeline, take_uncaptured_error};

const SHADER_SOURCE: &str = include_str!("../denoise_atrous.wgsl");
/// The distance between the taps of each pass; the five passes cover a 61 pixel radius.
const PASS_STEPS: [u32; 5] = [1, 2, 4, 8, 16];
const MAXIMUM_BUFFER_BYTES: u64 = 1 << 30;
/// Most workgroups one dispatch has in a dimension on any device; the filter dispatches a group per 8x8 pixels.
const MAXIMUM_WORKGROUPS_PER_DIMENSION: u32 = 65_535;

/// The reports of the device the filter runs on, to tell a failed filter from a finished one.
pub(crate) struct DeviceHealth<'a> {
    pub(crate) device_lost: &'a AtomicBool,
    pub(crate) device_error: &'a Mutex<String>,
    pub(crate) uncaptured_error: &'a Mutex<Option<String>>,
}

/// The guide planes of one traced image, row by row from the top (the layout `ResolvedImage` has).
pub(crate) struct DenoiseInput<'a> {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) rgba: &'a [f32],
    pub(crate) albedo: &'a [f32],
    pub(crate) normal: &'a [f32],
    pub(crate) depth: &'a [f32],
    pub(crate) variance: &'a [f32],
}

pub(crate) struct DenoiseOutput {
    pub(crate) rgba: Vec<f32>,
    pub(crate) compile_seconds: f64,
    pub(crate) upload_seconds: f64,
    /// From the submit of the seven dispatches until the device reports them done.
    pub(crate) gpu_seconds: f64,
    pub(crate) readback_seconds: f64,
}

fn denoise_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    let mut entries = vec![layout_entry(
        0,
        wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
    )];
    entries.extend((1..=7).map(|binding| storage_entry(binding, false)));
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("a-trous filter"),
        entries: &entries,
    })
}

fn float_buffer(device: &wgpu::Device, label: &str, values: &[f32], extra_usage: wgpu::BufferUsages) -> wgpu::Buffer {
    device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some(label),
        contents: bytemuck::cast_slice(values),
        usage: wgpu::BufferUsages::STORAGE | extra_usage,
    })
}

fn empty_light_buffer(device: &wgpu::Device, label: &str, pixel_count: u64) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: pixel_count * 16,
        usage: wgpu::BufferUsages::STORAGE,
        mapped_at_creation: false,
    })
}

fn parameter_buffer(device: &wgpu::Device, width: u32, height: u32, pass_step: u32, read_from_b: u32) -> wgpu::Buffer {
    let words = [width, height, pass_step, read_from_b];
    device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("a-trous parameters"),
        contents: bytemuck::cast_slice(&words),
        usage: wgpu::BufferUsages::UNIFORM,
    })
}

fn validate_input(input: &DenoiseInput) -> Result<()> {
    let pixel_count = input.width as usize * input.height as usize;
    if input.width == 0 || input.height == 0 {
        return Err(failure("The a-trous filter needs a width and a height of at least 1."));
    }
    let (groups_x, groups_y) = image_workgroups(input.width, input.height);
    if groups_x > MAXIMUM_WORKGROUPS_PER_DIMENSION || groups_y > MAXIMUM_WORKGROUPS_PER_DIMENSION {
        return Err(failure(format!(
            "The a-trous filter handles at most {} pixels per side, got {}x{}.",
            MAXIMUM_WORKGROUPS_PER_DIMENSION * 8,
            input.width,
            input.height
        )));
    }
    if pixel_count as u64 * 16 > MAXIMUM_BUFFER_BYTES {
        return Err(failure("The image is too large for the a-trous filter's buffers."));
    }
    let planes = [
        ("rgba", input.rgba.len(), pixel_count * 4),
        ("albedo", input.albedo.len(), pixel_count * 3),
        ("normal", input.normal.len(), pixel_count * 3),
        ("depth", input.depth.len(), pixel_count),
        ("variance", input.variance.len(), pixel_count),
    ];
    for (name, actual, expected) in planes {
        if actual != expected {
            return Err(failure(format!(
                "The a-trous filter expects {expected} floats in `{name}` for a {}x{} image, got {actual}.",
                input.width, input.height
            )));
        }
    }
    Ok(())
}

/// Stops with the stored message when the device was lost or rejected work while the filter ran, instead of reading back
/// a color buffer the failed filter left unfiltered or empty.
fn fail_if_filter_failed(health: &DeviceHealth<'_>, device_was_lost: bool) -> Result<()> {
    if let Some(reported) = take_uncaptured_error(health.uncaptured_error) {
        return Err(failure(format!(
            "The GPU rejected the a-trous filter ({reported}). The image is unfiltered: lower the image size and run the filter again."
        )));
    }
    if !device_was_lost && health.device_lost.load(Ordering::SeqCst) {
        let detail = health.device_error.lock().map(|stored| stored.clone()).unwrap_or_default();
        let reported = if detail.is_empty() { "no detail from the driver".to_string() } else { detail };
        return Err(failure(format!(
            "The GPU device was lost while the a-trous filter ran ({reported}). Create a new session or run the filter again."
        )));
    }
    Ok(())
}

/// Compiled compute pipelines for the a-trous filter, reused across frames on a session (#34).
pub(crate) struct DenoisePipelines {
    layout: wgpu::BindGroupLayout,
    prepare: wgpu::ComputePipeline,
    atrous: wgpu::ComputePipeline,
    finish: wgpu::ComputePipeline,
}

impl DenoisePipelines {
    pub(crate) fn compile(device: &wgpu::Device) -> Result<Self> {
        let layout = denoise_layout(device);
        Ok(Self {
            prepare: compile_compute_pipeline(device, SHADER_SOURCE.to_string(), "prepare", &layout)?,
            atrous: compile_compute_pipeline(device, SHADER_SOURCE.to_string(), "atrous", &layout)?,
            finish: compile_compute_pipeline(device, SHADER_SOURCE.to_string(), "finish", &layout)?,
            layout,
        })
    }
}

/// Filters the traced colour with the a-trous wavelet filter and returns linear RGBA with alpha 1.
pub(crate) fn atrous_denoise(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    pipelines: &DenoisePipelines,
    compile_seconds: f64,
    input: &DenoiseInput,
    health: &DeviceHealth<'_>,
) -> Result<DenoiseOutput> {
    validate_input(input)?;
    let device_was_lost = health.device_lost.load(Ordering::SeqCst);
    // An error reported before this call belongs to an earlier one.
    let _ = take_uncaptured_error(health.uncaptured_error);
    let pixel_count = input.width as u64 * input.height as u64;

    let upload_started = Instant::now();
    let color = float_buffer(device, "a-trous color", input.rgba, wgpu::BufferUsages::COPY_SRC);
    let albedo = float_buffer(device, "a-trous albedo", input.albedo, wgpu::BufferUsages::empty());
    let normal = float_buffer(device, "a-trous normal", input.normal, wgpu::BufferUsages::empty());
    let depth = float_buffer(device, "a-trous depth", input.depth, wgpu::BufferUsages::empty());
    let variance = float_buffer(device, "a-trous variance", input.variance, wgpu::BufferUsages::empty());
    let light_a = empty_light_buffer(device, "a-trous light a", pixel_count);
    let light_b = empty_light_buffer(device, "a-trous light b", pixel_count);
    let mut parameter_buffers = Vec::with_capacity(PASS_STEPS.len());
    let mut bind_groups = Vec::with_capacity(PASS_STEPS.len());
    for (pass_index, pass_step) in PASS_STEPS.iter().enumerate() {
        let parameters = parameter_buffer(device, input.width, input.height, *pass_step, (pass_index % 2) as u32);
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("a-trous pass"),
            layout: &pipelines.layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: parameters.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: color.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: albedo.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 3, resource: normal.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 4, resource: depth.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 5, resource: variance.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 6, resource: light_a.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 7, resource: light_b.as_entire_binding() },
            ],
        });
        parameter_buffers.push(parameters);
        bind_groups.push(bind_group);
    }
    let _ = device.poll(wgpu::PollType::wait_indefinitely());
    let upload_seconds = upload_started.elapsed().as_secs_f64();

    let groups = image_workgroups(input.width, input.height);
    let gpu_started = Instant::now();
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("a-trous filter"),
    });
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: None,
            timestamp_writes: None,
        });
        pass.set_pipeline(&pipelines.prepare);
        pass.set_bind_group(0, &bind_groups[0], &[]);
        pass.dispatch_workgroups(groups.0, groups.1, 1);
    }
    for bind_group in &bind_groups {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: None,
            timestamp_writes: None,
        });
        pass.set_pipeline(&pipelines.atrous);
        pass.set_bind_group(0, bind_group, &[]);
        pass.dispatch_workgroups(groups.0, groups.1, 1);
    }
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: None,
            timestamp_writes: None,
        });
        pass.set_pipeline(&pipelines.finish);
        pass.set_bind_group(0, &bind_groups[0], &[]);
        pass.dispatch_workgroups(groups.0, groups.1, 1);
    }
    queue.submit(Some(encoder.finish()));
    let _ = device.poll(wgpu::PollType::wait_indefinitely());
    let gpu_seconds = gpu_started.elapsed().as_secs_f64();

    let readback_result = fail_if_filter_failed(health, device_was_lost).and_then(|()| {
        let readback_started = Instant::now();
        let rgba = read_accumulation(device, queue, &color, pixel_count * 16)?;
        Ok((rgba, readback_started.elapsed().as_secs_f64()))
    });

    for parameters in &parameter_buffers {
        parameters.destroy();
    }
    color.destroy();
    albedo.destroy();
    normal.destroy();
    depth.destroy();
    variance.destroy();
    light_a.destroy();
    light_b.destroy();

    let (rgba, readback_seconds) = readback_result?;
    Ok(DenoiseOutput {
        rgba,
        compile_seconds,
        upload_seconds,
        gpu_seconds,
        readback_seconds,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn health<'a>(
        device_lost: &'a AtomicBool,
        device_error: &'a Mutex<String>,
        uncaptured_error: &'a Mutex<Option<String>>,
    ) -> DeviceHealth<'a> {
        DeviceHealth { device_lost, device_error, uncaptured_error }
    }

    #[test]
    fn a_width_past_the_dispatch_limit_is_refused_with_the_maximum() {
        let width = MAXIMUM_WORKGROUPS_PER_DIMENSION * 8 + 1;
        let input = DenoiseInput { width, height: 1, rgba: &[], albedo: &[], normal: &[], depth: &[], variance: &[] };
        let message = validate_input(&input).unwrap_err().reason;
        assert!(message.contains("at most 524280 pixels per side"), "{message}");
    }

    #[test]
    fn an_uncaptured_error_during_the_filter_fails_it_with_the_message() {
        let lost = AtomicBool::new(false);
        let message = Mutex::new(String::new());
        let uncaptured = Mutex::new(Some("Out of memory".to_string()));
        let failure_message = fail_if_filter_failed(&health(&lost, &message, &uncaptured), false).unwrap_err().reason;
        assert!(failure_message.contains("Out of memory"), "{failure_message}");
        assert!(uncaptured.lock().unwrap().is_none(), "the report is taken so the next call starts clean");
    }

    #[test]
    fn a_device_lost_during_the_filter_fails_it_but_an_older_loss_is_not_blamed() {
        let lost = AtomicBool::new(true);
        let message = Mutex::new("Unknown: TDR".to_string());
        let uncaptured = Mutex::new(None);
        let failure_message = fail_if_filter_failed(&health(&lost, &message, &uncaptured), false).unwrap_err().reason;
        assert!(failure_message.contains("TDR"), "{failure_message}");
        assert!(fail_if_filter_failed(&health(&lost, &message, &uncaptured), true).is_ok());
    }

    #[test]
    fn a_healthy_device_lets_the_filter_finish() {
        let lost = AtomicBool::new(false);
        let message = Mutex::new(String::new());
        let uncaptured = Mutex::new(None);
        assert!(fail_if_filter_failed(&health(&lost, &message, &uncaptured), false).is_ok());
    }
}
