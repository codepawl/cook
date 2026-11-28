//! Hardware ray traced stills for Crucible (issue #626). The packed scene tables of the browser path tracer go in, the WGSL
//! kernel runs on wgpu with ray queries (Vulkan), and the averaged linear colour comes back.

mod cycles;
mod host;

use std::any::Any;
use std::panic::{catch_unwind, AssertUnwindSafe};

use napi::bindgen_prelude::{Float32Array, Object, Uint32Array, Uint8Array};
use napi::{Env, Result};
use napi_derive::napi;

use crate::host::denoise::{atrous_denoise, DenoiseInput, DenoisePipelines, DeviceHealth};
use crate::host::device::failure;
use crate::host::js_buffer::{OwnedFloat32Array, OwnedUint8Array};
use crate::host::post::{apply_post, PostSettings};
use crate::host::film::{
    image_accumulation_bytes, image_workgroups, pad_texel_vectors, resolve_image, resolve_texels,
    texel_accumulation_bytes, texel_workgroups,
};
use crate::host::cycles_session::{
    CyclesRender, CyclesRenderReport, CyclesRenderRequest, CyclesSceneUpdate, CyclesSession,
};
use crate::host::cycles_update::UpdatableTable;
use crate::host::session::{
    discard_cached_device, get_cycles_device_context, note_environment_closing, note_environment_loaded, prepare_scene, run_cycles_lobe_probe, trace_samples, CyclesTrace, JobShape,
};

/// Registers the shutdown step that destroys the GPU device before the process exits (see `note_environment_closing`).
#[napi(module_exports)]
pub fn register_exit_cleanup(_exports: Object, env: Env) -> Result<()> {
    note_environment_loaded();
    env.add_env_cleanup_hook((), |()| note_environment_closing())?;
    Ok(())
}

/// Versions the JavaScript package compares against its own when it loads the addon (`loadNativeAddon` in index.mjs).
const ADDON_VERSION: &str = env!("COOK_PACKAGE_VERSION");
const ADDON_PACK_REVISION: u32 = parse_pack_revision(env!("COOK_PACK_REVISION"));

const fn parse_pack_revision(text: &str) -> u32 {
    let bytes = text.as_bytes();
    let mut value: u32 = 0;
    let mut index = 0;
    while index < bytes.len() {
        value = value * 10 + (bytes[index] - b'0') as u32;
        index += 1;
    }
    value
}

#[napi(object)]
pub struct AddonBuildInfo {
    /// `version` of package.json when the addon was built.
    pub version: String,
    /// `PACK_REVISION` of pack-input-v2.mjs when the addon was built: the kernel's input layout revision.
    pub pack_revision: u32,
    /// Size in bytes of the KernelParamsV2 block the kernel reads; the JS package must write blocks of the same size.
    pub kernel_params_bytes: u32,
}

/// What this addon was built from. Addons built before this export existed lack it; index.mjs treats that as unknown.
#[napi]
pub fn addon_build_info() -> AddonBuildInfo {
    AddonBuildInfo {
        version: ADDON_VERSION.to_string(),
        pack_revision: ADDON_PACK_REVISION,
        kernel_params_bytes: crate::host::session::KERNEL_PARAMS_V2_BYTES as u32,
    }
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        return (*message).to_string();
    }
    if let Some(message) = payload.downcast_ref::<String>() {
        return message.clone();
    }
    "no message".to_string()
}

fn panic_error(entry_point: &str, payload: &(dyn Any + Send)) -> napi::Error {
    failure(&format!(
        "Cook's native tracer hit an internal error in {entry_point}: {}. This is a bug in Cook; report it with the scene and the GPU name.",
        panic_message(payload)
    ))
}

/// Turns a panic inside an entry point into a JavaScript error instead of aborting the process. The closure owns its
/// inputs. The process-wide device cache is the one shared thing it touches, and a panic may have left that device
/// mid submit, so the cache is dropped and the next call opens a fresh device. A session is closed by `guard_session_call`.
fn guard_panics<Value>(entry_point: &str, body: impl FnOnce() -> Result<Value>) -> Result<Value> {
    guard_panics_then(entry_point, body, discard_cached_device)
}

fn guard_panics_then<Value>(
    entry_point: &str,
    body: impl FnOnce() -> Result<Value>,
    after_panic: impl FnOnce(),
) -> Result<Value> {
    match catch_unwind(AssertUnwindSafe(body)) {
        Ok(outcome) => outcome,
        Err(payload) => {
            let _ = catch_unwind(AssertUnwindSafe(after_panic));
            Err(panic_error(entry_point, payload.as_ref()))
        }
    }
}

/// Runs `body` on `target`. A panic can leave the target half updated, so `close_target` runs and the panic becomes an error.
fn guard_target_call<Target, Value>(
    target: &mut Target,
    entry_point: &str,
    body: impl FnOnce(&mut Target) -> Result<Value>,
    close_target: impl FnOnce(&mut Target),
) -> Result<Value> {
    match catch_unwind(AssertUnwindSafe(|| body(&mut *target))) {
        Ok(outcome) => outcome,
        Err(payload) => {
            let _ = catch_unwind(AssertUnwindSafe(|| close_target(&mut *target)));
            Err(panic_error(entry_point, payload.as_ref()))
        }
    }
}

const KERNEL_SOURCE: &str = include_str!("kernel.wgsl");
/// The texel entry point of the light bake, appended to the kernel for a bake only.
const TEXEL_SOURCE: &str = include_str!("texel.wgsl");

#[napi(object)]
pub struct NativeTraceInput {
    /// The 9 texel triangle table of `packTriangles`, in BVH order, as float32 data.
    pub triangles: Float32Array,
    /// How many triangles the table holds; the table itself is padded to whole texture rows.
    pub triangle_count: u32,
    pub materials: Float32Array,
    pub lights: Float32Array,
    /// The texture atlas as 32 bit words.
    pub atlas: Uint32Array,
    pub environment_colors: Float32Array,
    pub environment_tables: Float32Array,
    /// The 16 vec4 parameter block of `pack-input.mjs`, as bytes.
    pub parameters: Uint8Array,
}

#[napi(object)]
pub struct NativeTraceInputV2 {
    pub schema_version: u32,
    pub kernel_params: Uint8Array,
    pub instances: Uint8Array,
    pub instance_count: u32,
    pub triangles: Uint8Array,
    pub triangle_count: u32,
    pub materials: Uint8Array,
    pub material_count: u32,
    pub emissive_triangles: Uint8Array,
    pub emissive_triangle_count: u32,
    pub lights: Uint8Array,
    pub light_count: u32,
    pub light_tree_nodes: Uint8Array,
    pub light_tree_node_count: u32,
    /// Emitters in tree order (FORMAT-v2 section 7b); absent in inputs packed before the light tree landed.
    pub light_tree_emitters: Option<Uint8Array>,
    pub light_tree_emitter_count: Option<u32>,
    /// Emitter slot of every unified emitter (analytic lights first, then emissive triangles).
    pub light_to_tree: Option<Uint32Array>,
    pub texture_descriptors: Uint8Array,
    pub texture_count: u32,
    pub texture_texels: Uint32Array,
    pub environment_texels: Float32Array,
}

#[napi(object)]
pub struct NativeTraceOptions {
    pub width: u32,
    pub height: u32,
    pub samples: u32,
    /// Stop with an error once the trace has run this long (checked every few samples); absent means no limit.
    pub max_seconds: Option<f64>,
    /// Selects `"legacy"` (default) or `"cycles"`.
    pub kernel: Option<String>,
}

#[napi(object)]
pub struct NativeCyclesTraceOptions {
    pub width: u32,
    pub height: u32,
    pub samples: u32,
    pub samples_per_dispatch: Option<u32>,
    /// The longest one dispatch may run in milliseconds; the frame is cut into pixel tiles and sample batches to fit it.
    /// Absent keeps whole-image dispatches of about half a second.
    pub dispatch_budget_ms: Option<f64>,
    pub max_seconds: Option<f64>,
    pub bootstrap_kernel: Option<bool>,
    /// `"none"` (default) or `"atrous"`: also filter the image with the edge-avoiding a-trous wavelet filter.
    pub denoise: Option<String>,
    /// A KernelParamsV2 block for this render (a session frame with another camera or render settings of the same scene);
    /// absent means the block of the input.
    pub kernel_params: Option<Uint8Array>,
    /// Session only: add this call's samples to the film instead of starting a new image.
    pub accumulate: Option<bool>,
    /// Session only: the sample count of the whole image a progressive film builds; the first accumulating call sets it.
    pub target_samples: Option<u32>,
    /// Session only: the post stage that also turns the film into 8-bit display RGBA (`display` of the result).
    pub post: Option<NativePostOptions>,
}

/// The post stage of a session render or resolve. `index.mjs` validates the public options and fills every field, so the
/// addon receives one complete look.
#[napi(object)]
pub struct NativePostOptions {
    pub exposure: f64,
    /// `"standard"`, `"aces"`, `"agx"` or `"neutral"`.
    pub view_transform: String,
    pub white_balance: f64,
    /// Red, green and blue.
    pub lift: Vec<f64>,
    pub gamma: Vec<f64>,
    pub gain: Vec<f64>,
    pub bloom_strength: f64,
    pub bloom_radius: f64,
    pub bloom_threshold: f64,
    pub grain_amount: f64,
    pub grain_seed: u32,
    pub vignette_strength: f64,
}

fn three_floats(values: &[f64], field: &str) -> Result<[f32; 3]> {
    if values.len() != 3 {
        return Err(failure(format!("Post {field} needs three numbers (red, green, blue), got {}.", values.len())));
    }
    Ok([values[0] as f32, values[1] as f32, values[2] as f32])
}

fn post_settings(options: &NativePostOptions) -> Result<PostSettings> {
    Ok(PostSettings {
        exposure: options.exposure as f32,
        view_transform: options.view_transform.clone(),
        white_balance: options.white_balance as f32,
        lift: three_floats(&options.lift, "lift")?,
        gamma: three_floats(&options.gamma, "gamma")?,
        gain: three_floats(&options.gain, "gain")?,
        bloom_strength: options.bloom_strength as f32,
        bloom_radius: options.bloom_radius as f32,
        bloom_threshold: options.bloom_threshold as f32,
        grain_amount: options.grain_amount as f32,
        grain_seed: options.grain_seed,
        vignette_strength: options.vignette_strength as f32,
    })
}

#[napi(object)]
pub struct DenoiseAtrousOptions {
    pub width: u32,
    pub height: u32,
    /// Linear RGBA, four floats per pixel.
    pub rgba: Float32Array,
    pub albedo: Float32Array,
    /// Three floats per pixel; the filter normalises them.
    pub normal: Float32Array,
    pub depth: Float32Array,
    pub variance: Float32Array,
}

#[napi(object)]
pub struct DenoiseAtrousResult {
    pub rgba: OwnedFloat32Array,
    pub compile_seconds: f64,
    pub upload_seconds: f64,
    pub gpu_seconds: f64,
    pub readback_seconds: f64,
}

#[napi(object)]
pub struct ProbeCyclesLobeOptions {
    pub width: u32,
    pub height: u32,
    pub kernel_params: Uint8Array,
    pub materials: Uint8Array,
    pub texture_descriptors: Option<Uint8Array>,
    pub texture_texels: Option<Uint32Array>,
    pub max_seconds: Option<f64>,
    pub bootstrap_kernel: Option<bool>,
}

#[napi(object)]
pub struct NativeTexels {
    /// How many lightmap texels the two lists hold.
    pub count: u32,
    /// World positions, three floats per texel.
    pub points: Float32Array,
    /// Unit surface normals, three floats per texel.
    pub normals: Float32Array,
}

#[napi(object)]
pub struct NativeTexelOptions {
    pub samples: u32,
    /// As for `NativeTraceOptions`.
    pub max_seconds: Option<f64>,
}

#[napi(object)]
pub struct NativeTexelResult {
    /// The mean light that arrives at each texel, three floats per texel.
    pub radiance: OwnedFloat32Array,
    /// The share of first rays that left the scene, per texel.
    pub escaped: OwnedFloat32Array,
    pub adapter: String,
    pub backend: String,
    pub setup_seconds: f64,
    pub compile_seconds: f64,
    pub upload_seconds: f64,
    pub acceleration_build_seconds: f64,
    pub traced_seconds: f64,
}

#[napi(object)]
pub struct NativeTraceResult {
    /// Linear RGBA, averaged over the samples, row by row from the top.
    pub rgba: OwnedFloat32Array,
    /// The `rgba` image after the a-trous filter (biased: smoothed, not converged); present only when `denoise` was `"atrous"`.
    pub denoised_rgba: Option<OwnedFloat32Array>,
    /// With a `post` option: 8-bit sRGB RGBA, four bytes per pixel, made from `denoisedRgba` when present, else from `rgba`.
    pub display: Option<OwnedUint8Array>,
    /// What the post stage took in seconds, excluding its pipeline compile: upload, the dispatches, readback of the 8-bit image.
    pub post_seconds: Option<f64>,
    /// What the filter took in seconds, excluding its one-time pipeline compile: upload, the seven dispatches, readback.
    pub denoise_seconds: Option<f64>,
    /// Only the seven dispatches, from submit until the device finished them.
    pub denoise_gpu_seconds: Option<f64>,
    pub denoise_compile_seconds: Option<f64>,
    /// First-hit albedo and normal (three floats per pixel, averaged over the samples; normalise the normal), the first-hit
    /// depth and the variance of each pixel's mean luminance: the features the wavelet and OIDN denoisers read.
    pub albedo: OwnedFloat32Array,
    pub normal: OwnedFloat32Array,
    pub depth: OwnedFloat32Array,
    pub variance: OwnedFloat32Array,
    /// The mean number of samples a pixel drew: below the requested count when `noise_threshold` stopped converged pixels.
    pub average_samples: f64,
    /// The samples each dispatch drew, as given or as chosen automatically (Cycles kernel only; absent for the legacy kernel).
    pub samples_per_dispatch: Option<u32>,
    /// The longest single dispatch in seconds, measured when dispatches are sized by time (absent for a fixed batch).
    pub longest_dispatch_seconds: Option<f64>,
    /// How many dispatches the samples were drawn in (Cycles kernel only).
    pub dispatch_count: Option<u32>,
    /// With `dispatchBudgetMs`: the pixels inside the image of the smallest and the largest tile one dispatch covered.
    pub smallest_tile_pixels: Option<u32>,
    pub largest_tile_pixels: Option<u32>,
    pub adapter: String,
    pub backend: String,
    /// "EXPERIMENTAL_RAY_QUERY" when the device the trace ran on was opened with ray queries (the tracer needs them).
    pub features: String,
    /// What the on-disk pipeline cache did when the device opened: "warm" (a file from an earlier process was loaded, so a
    /// kernel variant it holds skips the compile), "cold" (enabled, nothing stored yet), "off" (`COOK_PIPELINE_CACHE=off`
    /// or no per-user folder) or "unsupported" (the adapter has no pipeline caches). `compileSeconds` is what the compile cost.
    pub pipeline_cache: String,
    pub setup_seconds: f64,
    /// What this call spent compiling the kernel pipeline, apart from `tracedSeconds`. 0 when the session already held it.
    pub compile_seconds: f64,
    pub upload_seconds: f64,
    pub acceleration_build_seconds: f64,
    pub traced_seconds: f64,
}

fn parse_denoise_option(requested: Option<&str>) -> Result<bool> {
    match requested {
        None | Some("none") => Ok(false),
        Some("atrous") => Ok(true),
        Some(other) => Err(failure(format!(
            "Invalid denoise option {other:?}: pass \"none\" (default) or \"atrous\"."
        ))),
    }
}

fn select_kernel_source(requested_kernel: Option<&str>) -> Result<(String, bool)> {
    let kernel_name = match requested_kernel {
        Some(name) => name,
        None => "legacy",
    };
    match kernel_name {
        "legacy" => Ok((KERNEL_SOURCE.to_string(), true)),
        "cycles" => {
            let _ = cycles::assemble_cycles_kernel()?;
            Err(failure(
                "traceScene requires FORMAT-v2 buffers when kernel is \"cycles\"; call traceNative or traceSceneCycles.",
            ))
        }
        other => Err(failure(format!(
            "Invalid native kernel {other:?}: pass \"legacy\" or \"cycles\" in options.kernel or JS67_NATIVE_KERNEL."
        ))),
    }
}

/// Traces the packed legacy v1 scene on the GPU with hardware ray queries.
#[napi]
pub fn trace_scene(input: NativeTraceInput, options: NativeTraceOptions) -> Result<NativeTraceResult> {
    guard_panics("trace_scene", || {
        let (source, rewrite_specialization_flags) = select_kernel_source(options.kernel.as_deref())?;
        let pixel_count = options.width as u64 * options.height as u64;
        let accumulation_bytes = image_accumulation_bytes(options.width, options.height);
        let prepared = prepare_scene(
            &input,
            JobShape {
                source,
                entry_point: "main",
                rewrite_specialization_flags,
                accumulation_bytes,
                extra_buffers: Vec::new(),
            },
        )?;
        let groups = image_workgroups(options.width, options.height);
        let (sums, traced_seconds) = trace_samples(&prepared, options.samples, groups, accumulation_bytes, options.max_seconds)?;
        let resolved = resolve_image(&sums, pixel_count);
        Ok(NativeTraceResult {
            rgba: OwnedFloat32Array(resolved.rgba),
            denoised_rgba: None,
            display: None,
            post_seconds: None,
            denoise_seconds: None,
            denoise_gpu_seconds: None,
            denoise_compile_seconds: None,
            albedo: OwnedFloat32Array(resolved.albedo),
            normal: OwnedFloat32Array(resolved.normal),
            depth: OwnedFloat32Array(resolved.depth),
            variance: OwnedFloat32Array(resolved.variance),
            average_samples: resolved.average_samples,
            samples_per_dispatch: None,
            longest_dispatch_seconds: None,
            dispatch_count: None,
            smallest_tile_pixels: None,
            largest_tile_pixels: None,
            adapter: prepared.adapter_name,
            backend: prepared.backend_name,
            features: prepared.features,
            pipeline_cache: "off".to_string(),
            setup_seconds: prepared.setup_seconds,
            compile_seconds: prepared.compile_seconds,
            upload_seconds: prepared.upload_seconds,
            acceleration_build_seconds: prepared.acceleration_build_seconds,
            traced_seconds,
        })
    })
}

/// The frame bookkeeping of a session render: what was reused instead of rebuilt.
#[napi(object)]
pub struct NativeSessionReport {
    /// The session already held the compiled pipeline this frame needed (no shader compile).
    pub pipeline_reused: bool,
    /// The acceleration structures were built by an earlier call (no build for this frame).
    pub acceleration_reused: bool,
    /// The film and its bind group were kept from the previous frame (same image size).
    pub film_reused: bool,
    /// How many frames the session finished before this one.
    pub frame_index: u32,
    /// The index of the first sample this call drew: 0, or where the progressive film left off.
    pub first_sample: u32,
    /// How many samples per pixel the film holds after this call.
    pub film_samples: u32,
    /// The sample count the progressive film was started for; absent for a plain frame.
    pub target_samples: Option<u32>,
}

#[napi(object)]
pub struct NativeSessionRenderResult {
    pub trace: NativeTraceResult,
    pub session: NativeSessionReport,
}

#[napi(object)]
pub struct NativeSessionResolveOptions {
    /// `"none"` (default) or `"atrous"`, as for a render.
    pub denoise: Option<String>,
    /// The post stage, as for a render.
    pub post: Option<NativePostOptions>,
}

/// The tables of a session update that changed, and the kernel parameters of the new input.
#[napi(object)]
pub struct NativeSessionUpdateOptions {
    pub kernel_params: Uint8Array,
    /// A new triangle table of any length: a geometry update (the meshes it holds are placed by `instances`).
    pub triangles: Option<Uint8Array>,
    pub instances: Option<Uint8Array>,
    pub materials: Option<Uint8Array>,
    pub emissive_triangles: Option<Uint8Array>,
    pub lights: Option<Uint8Array>,
    pub light_tree_nodes: Option<Uint8Array>,
    pub light_tree_emitters: Option<Uint8Array>,
    pub light_to_tree: Option<Uint32Array>,
}

#[napi(object)]
pub struct NativeSessionUpdateReport {
    /// The tables whose buffers were replaced, by their input names.
    pub uploaded_tables: Vec<String>,
    /// The TLAS was rebuilt over the kept BLAS because a transform or a ray visibility changed. The pinned wgpu has no refit.
    pub acceleration_rebuilt: bool,
    /// How many meshes got a new BLAS because their triangles changed (a geometry update).
    pub changed_meshes: u32,
    /// How many instance records differ from the old table.
    pub changed_instances: u32,
    /// The new tables change what the kernel text is specialized for, so the next render compiles a new pipeline.
    pub kernel_respecialized: bool,
    pub upload_seconds: f64,
    pub acceleration_rebuild_seconds: f64,
    pub update_seconds: f64,
}

/// Renders one frame on a session and resolves the film into the result object.
fn render_session_frame(
    session: &mut CyclesSession,
    options: &NativeCyclesTraceOptions,
) -> Result<NativeSessionRenderResult> {
    let use_atrous_filter = parse_denoise_option(options.denoise.as_deref())?;
    let request = CyclesRenderRequest {
        width: options.width,
        height: options.height,
        samples: options.samples,
        samples_per_dispatch: options.samples_per_dispatch,
        dispatch_budget_ms: options.dispatch_budget_ms,
        max_seconds: options.max_seconds,
        bootstrap_kernel: options.bootstrap_kernel.unwrap_or(false),
        kernel_params: options.kernel_params.as_deref(),
        accumulate: options.accumulate.unwrap_or(false),
        target_samples: options.target_samples,
    };
    let render = session.render(&request)?;
    session_render_result(session, options.width, options.height, use_atrous_filter, options.post.as_ref(), render)
}

/// Resolves the sums of a session render (or of the film as it stands) into the result object.
fn session_render_result(
    session: &CyclesSession,
    width: u32,
    height: u32,
    use_atrous_filter: bool,
    post: Option<&NativePostOptions>,
    render: CyclesRender,
) -> Result<NativeSessionRenderResult> {
    let pixel_count = width as u64 * height as u64;
    let resolved = resolve_image(&render.trace.sums, pixel_count);
    let context = session.device_context();
    let filtered = if use_atrous_filter {
        let (pipelines, compile_seconds) = session.denoise_pipelines()?;
        Some(atrous_denoise(
            &context.device,
            &context.queue,
            pipelines,
            compile_seconds,
            &DenoiseInput {
                width,
                height,
                rgba: &resolved.rgba,
                albedo: &resolved.albedo,
                normal: &resolved.normal,
                depth: &resolved.depth,
                variance: &resolved.variance,
            },
            &DeviceHealth {
                device_lost: &context.device_lost,
                device_error: &context.device_error,
                uncaptured_error: &context.uncaptured_error,
            },
        )?)
    } else {
        None
    };
    let post_output = match post {
        Some(post_options) => {
            let film_rgba = filtered.as_ref().map_or(resolved.rgba.as_slice(), |output| output.rgba.as_slice());
            Some(apply_post(
                &context.device,
                &context.queue,
                session.post_pipelines()?,
                film_rgba,
                width,
                height,
                &post_settings(post_options)?,
                &DeviceHealth {
                    device_lost: &context.device_lost,
                    device_error: &context.device_error,
                    uncaptured_error: &context.uncaptured_error,
                },
            )?)
        }
        None => None,
    };
    let post_seconds = post_output.as_ref().map(|output| output.seconds);
    let denoise_seconds = filtered.as_ref().map(|output| output.upload_seconds + output.gpu_seconds + output.readback_seconds);
    let denoise_gpu_seconds = filtered.as_ref().map(|output| output.gpu_seconds);
    let denoise_compile_seconds = filtered.as_ref().map(|output| output.compile_seconds);
    let trace = NativeTraceResult {
        rgba: OwnedFloat32Array(resolved.rgba),
        denoised_rgba: filtered.map(|output| OwnedFloat32Array(output.rgba)),
        display: post_output.map(|output| OwnedUint8Array(output.display)),
        post_seconds,
        denoise_seconds,
        denoise_gpu_seconds,
        denoise_compile_seconds,
        albedo: OwnedFloat32Array(resolved.albedo),
        normal: OwnedFloat32Array(resolved.normal),
        depth: OwnedFloat32Array(resolved.depth),
        variance: OwnedFloat32Array(resolved.variance),
        average_samples: resolved.average_samples,
        samples_per_dispatch: (render.trace.largest_batch > 0).then_some(render.trace.largest_batch),
        longest_dispatch_seconds: render.trace.longest_dispatch_seconds,
        dispatch_count: (render.trace.dispatch_count > 0).then_some(render.trace.dispatch_count),
        smallest_tile_pixels: render.trace.smallest_tile_pixels.map(|pixels| pixels as u32),
        largest_tile_pixels: render.trace.largest_tile_pixels.map(|pixels| pixels as u32),
        adapter: context.adapter_name.clone(),
        backend: context.backend_name.clone(),
        features: context.features.clone(),
        pipeline_cache: context.pipeline_cache.to_string(),
        setup_seconds: render.report.setup_seconds,
        compile_seconds: render.report.compile_seconds,
        upload_seconds: render.report.upload_seconds,
        acceleration_build_seconds: render.report.acceleration_build_seconds,
        traced_seconds: render.trace.traced_seconds,
    };
    let session_report = NativeSessionReport {
        pipeline_reused: render.report.pipeline_reused,
        acceleration_reused: render.report.acceleration_reused,
        film_reused: render.report.film_reused,
        frame_index: render.report.frame_index,
        first_sample: render.report.first_sample,
        film_samples: render.report.film_samples,
        target_samples: render.report.target_samples,
    };
    Ok(NativeSessionRenderResult { trace, session: session_report })
}

/// The film of a session as it stands, resolved without tracing: the report says nothing was compiled, built or drawn.
fn resolve_session_film(session: &mut CyclesSession, options: &NativeSessionResolveOptions) -> Result<NativeSessionRenderResult> {
    let use_atrous_filter = parse_denoise_option(options.denoise.as_deref())?;
    let film = session.read_film()?;
    let film_samples = film.film_samples;
    let render = CyclesRender {
        trace: CyclesTrace { sums: film.sums, traced_seconds: 0.0, largest_batch: 0,
            longest_dispatch_seconds: None,
            dispatch_count: 0,
            smallest_tile_pixels: None,
            largest_tile_pixels: None,
        },
        report: CyclesRenderReport {
            setup_seconds: 0.0,
            compile_seconds: 0.0,
            upload_seconds: 0.0,
            acceleration_build_seconds: 0.0,
            pipeline_reused: true,
            acceleration_reused: true,
            film_reused: true,
            frame_index: film.frame_index,
            first_sample: film_samples,
            film_samples,
            target_samples: film.target_samples,
        },
    };
    session_render_result(session, film.width, film.height, use_atrous_filter, options.post.as_ref(), render)
}

fn update_tables<'a>(options: &'a NativeSessionUpdateOptions) -> Vec<(UpdatableTable, &'a [u8])> {
    let mut tables: Vec<(UpdatableTable, &'a [u8])> = Vec::new();
    let byte_tables = [
        (UpdatableTable::Instances, &options.instances),
        (UpdatableTable::Materials, &options.materials),
        (UpdatableTable::EmissiveTriangles, &options.emissive_triangles),
        (UpdatableTable::Lights, &options.lights),
        (UpdatableTable::LightTreeNodes, &options.light_tree_nodes),
        (UpdatableTable::LightTreeEmitters, &options.light_tree_emitters),
    ];
    for (table, bytes) in byte_tables {
        if let Some(bytes) = bytes {
            tables.push((table, &bytes[..]));
        }
    }
    if let Some(words) = &options.light_to_tree {
        tables.push((UpdatableTable::LightToTree, bytemuck::cast_slice::<u32, u8>(words)));
    }
    tables
}

/// Traces a packed `FORMAT-v2` scene on the GPU using the assembled Cycles-parity WGSL kernel: a session that renders once.
#[napi]
pub fn trace_scene_cycles(input: NativeTraceInputV2, options: NativeCyclesTraceOptions) -> Result<NativeTraceResult> {
    guard_panics("trace_scene_cycles", || {
        parse_denoise_option(options.denoise.as_deref())?;
        let mut session = CyclesSession::create(&input)?;
        let rendered = render_session_frame(&mut session, &options)?;
        Ok(rendered.trace)
    })
}

/// A scene kept on the GPU between frames (issue 896): the device handle, the scene tables, the acceleration structures,
/// the compiled pipeline and the film. `createNativeSession` in index.mjs is the way to make one.
#[napi]
pub struct NativeCyclesSession {
    session: CyclesSession,
}

impl NativeCyclesSession {
    /// Runs one session call with panics turned into errors. A panic can leave the session half updated, so it is closed:
    /// every later call fails with the closed-session error instead of rendering from a broken scene.
    fn guard_session_call<Value>(
        &mut self,
        entry_point: &str,
        body: impl FnOnce(&mut CyclesSession) -> Result<Value>,
    ) -> Result<Value> {
        guard_target_call(&mut self.session, entry_point, body, |session| session.close())
    }
}

#[napi]
impl NativeCyclesSession {
    #[napi(constructor)]
    pub fn new(input: NativeTraceInputV2) -> Result<Self> {
        let session = guard_panics("NativeCyclesSession", || CyclesSession::create(&input))?;
        Ok(NativeCyclesSession { session })
    }

    /// Renders one frame of the session's scene. `options.kernelParams` may bring another camera or render settings of the same scene.
    #[napi]
    pub fn render(&mut self, options: NativeCyclesTraceOptions) -> Result<NativeSessionRenderResult> {
        self.guard_session_call("render", |session| render_session_frame(session, &options))
    }

    /// Starts the progressive image over: clears the film, keeps the scene and the pipeline.
    #[napi]
    pub fn reset(&mut self) -> Result<()> {
        self.guard_session_call("reset", |session| session.reset())
    }

    /// The film as it stands (the average of every sample drawn so far), without tracing.
    #[napi]
    pub fn resolve(&mut self, options: NativeSessionResolveOptions) -> Result<NativeSessionRenderResult> {
        self.guard_session_call("resolve", |session| resolve_session_film(session, &options))
    }

    /// Replaces scene tables (materials, lights, emission, instance transforms, and with `triangles` the geometry) without rebuilding the
    /// pipeline or the BLAS. Clears the film.
    #[napi]
    pub fn update(&mut self, options: NativeSessionUpdateOptions) -> Result<NativeSessionUpdateReport> {
        self.guard_session_call("update", |session| {
            let update = CyclesSceneUpdate {
                kernel_params: &options.kernel_params,
                tables: update_tables(&options),
                triangles: options.triangles.as_deref(),
            };
            let report = session.update(&update)?;
            Ok(NativeSessionUpdateReport {
                uploaded_tables: report.uploaded_tables.iter().map(|name| name.to_string()).collect(),
                acceleration_rebuilt: report.acceleration_rebuilt,
                changed_meshes: report.changed_meshes,
                changed_instances: report.changed_instances,
                kernel_respecialized: report.kernel_respecialized,
                upload_seconds: report.upload_seconds,
                acceleration_rebuild_seconds: report.acceleration_rebuild_seconds,
                update_seconds: report.update_seconds,
            })
        })
    }

    /// Frees the card; every later `render` fails.
    #[napi]
    pub fn close(&mut self) {
        self.session.close();
    }
}

/// Filters a traced image with the edge-avoiding a-trous wavelet filter on the GPU (spatial only; the result is biased).
#[napi]
pub fn denoise_atrous(options: DenoiseAtrousOptions) -> Result<DenoiseAtrousResult> {
    guard_panics("denoise_atrous", || {
        let context = get_cycles_device_context()?;
        let compile_started = std::time::Instant::now();
        let pipelines = DenoisePipelines::compile(&context.device)?;
        let compile_seconds = compile_started.elapsed().as_secs_f64();
        let output = atrous_denoise(
            &context.device,
            &context.queue,
            &pipelines,
            compile_seconds,
            &DenoiseInput {
                width: options.width,
                height: options.height,
                rgba: &options.rgba,
                albedo: &options.albedo,
                normal: &options.normal,
                depth: &options.depth,
                variance: &options.variance,
            },
            &DeviceHealth {
                device_lost: &context.device_lost,
                device_error: &context.device_error,
                uncaptured_error: &context.uncaptured_error,
            },
        )?;
        Ok(DenoiseAtrousResult {
            rgba: OwnedFloat32Array(output.rgba),
            compile_seconds: output.compile_seconds,
            upload_seconds: output.upload_seconds,
            gpu_seconds: output.gpu_seconds,
            readback_seconds: output.readback_seconds,
        })
    })
}

/// Dispatches `"test_lobe_samples"` on the assembled Cycles WGSL shader and returns all 4 raw `film_accumulation` planes.
#[napi]
pub fn probe_cycles_lobe(options: ProbeCyclesLobeOptions) -> Result<OwnedFloat32Array> {
    guard_panics("probe_cycles_lobe", || {
        let source = cycles::assemble_cycles_kernel_entry(
            "test_lobe_samples",
            options.bootstrap_kernel.unwrap_or(false),
        )?;
        let raw_planes = run_cycles_lobe_probe(&options, source)?;
        Ok(OwnedFloat32Array(raw_planes))
    })
}

/// The light that reaches each lightmap texel: `options.samples` cosine weighted paths from every texel, traced with the
/// scene's ray queries. The parameter block of `input` carries the lights, the bounces and the seed; its texel count and
/// sample count words are the ones `buildNativeTexelInput` writes.
#[napi]
pub fn trace_texels(input: NativeTraceInput, texels: NativeTexels, options: NativeTexelOptions) -> Result<NativeTexelResult> {
    guard_panics("trace_texels", || {
        let count = texels.count as usize;
        if count == 0 || texels.points.len() < count * 3 || texels.normals.len() < count * 3 {
            return Err(failure("The texel points and normals must hold three floats for each of `count` texels."));
        }
        let accumulation_bytes = texel_accumulation_bytes(count);
        let prepared = prepare_scene(
            &input,
            JobShape {
                source: format!("{KERNEL_SOURCE}\n{TEXEL_SOURCE}"),
                entry_point: "bakeTexels",
                rewrite_specialization_flags: true,
                accumulation_bytes,
                extra_buffers: vec![
                    ("texel points", pad_texel_vectors(&texels.points, count)),
                    ("texel normals", pad_texel_vectors(&texels.normals, count)),
                ],
            },
        )?;
        let groups = texel_workgroups(count as u32);
        let (sums, traced_seconds) = trace_samples(&prepared, options.samples, groups, accumulation_bytes, options.max_seconds)?;
        let resolved = resolve_texels(&sums, count, options.samples);
        Ok(NativeTexelResult {
            radiance: OwnedFloat32Array(resolved.radiance),
            escaped: OwnedFloat32Array(resolved.escaped),
            adapter: prepared.adapter_name,
            backend: prepared.backend_name,
            setup_seconds: prepared.setup_seconds,
            compile_seconds: prepared.compile_seconds,
            upload_seconds: prepared.upload_seconds,
            acceleration_build_seconds: prepared.acceleration_build_seconds,
            traced_seconds,
        })
    })
}

#[cfg(test)]
mod panic_guard_tests {
    use super::*;

    fn panicking_with_text() -> Result<u32> {
        panic!("static text");
    }

    #[test]
    fn a_panic_with_a_str_message_becomes_an_error_that_names_the_entry_point() {
        let error = guard_panics_then("trace_scene", panicking_with_text, || {}).unwrap_err();
        assert!(error.reason.contains("trace_scene"), "{}", error.reason);
        assert!(error.reason.contains("static text"), "{}", error.reason);
    }

    #[test]
    fn a_panic_with_a_string_message_keeps_the_message() {
        let error = guard_panics_then("denoise_atrous", || -> Result<u32> { panic!("{} lights", 3) }, || {}).unwrap_err();
        assert!(error.reason.contains("denoise_atrous"), "{}", error.reason);
        assert!(error.reason.contains("3 lights"), "{}", error.reason);
    }

    #[test]
    fn a_panic_with_another_payload_falls_back_to_no_message() {
        let error = guard_panics_then(
            "trace_texels",
            || -> Result<u32> { std::panic::panic_any(42_u32) },
            || {},
        )
        .unwrap_err();
        assert!(error.reason.contains("trace_texels"), "{}", error.reason);
        assert!(error.reason.contains("no message"), "{}", error.reason);
    }

    #[test]
    fn a_successful_call_passes_through_and_skips_the_cleanup() {
        let mut cleanup_ran = false;
        let outcome = guard_panics_then("trace_scene", || Ok(7_u32), || cleanup_ran = true);
        assert_eq!(outcome.unwrap(), 7);
        assert!(!cleanup_ran);
    }

    #[test]
    fn an_error_returned_without_a_panic_is_kept_and_skips_the_cleanup() {
        let mut cleanup_ran = false;
        let error = guard_panics_then("trace_scene", || -> Result<u32> { Err(failure("bad input")) }, || cleanup_ran = true)
            .unwrap_err();
        assert_eq!(error.reason, "bad input");
        assert!(!cleanup_ran);
    }

    #[test]
    fn a_panic_runs_the_cleanup_and_a_panicking_cleanup_does_not_hide_the_error() {
        let error = guard_panics_then("trace_scene", panicking_with_text, || panic!("cleanup failed")).unwrap_err();
        assert!(error.reason.contains("static text"), "{}", error.reason);
    }

    struct FakeSession {
        closed: bool,
    }

    #[test]
    fn a_panic_in_a_target_call_closes_the_target_and_names_the_entry_point() {
        let mut session = FakeSession { closed: false };
        let error = guard_target_call(
            &mut session,
            "render",
            |_| -> Result<u32> { panic!("device lost mid frame") },
            |target| target.closed = true,
        )
        .unwrap_err();
        assert!(session.closed);
        assert!(error.reason.contains("render"), "{}", error.reason);
        assert!(error.reason.contains("device lost mid frame"), "{}", error.reason);
    }

    #[test]
    fn a_target_call_that_succeeds_or_fails_normally_leaves_the_target_open() {
        let mut session = FakeSession { closed: false };
        let value = guard_target_call(&mut session, "reset", |_| Ok(5_u32), |target| target.closed = true).unwrap();
        assert_eq!(value, 5);
        let error = guard_target_call(
            &mut session,
            "reset",
            |_| -> Result<u32> { Err(failure("bad options")) },
            |target| target.closed = true,
        )
        .unwrap_err();
        assert_eq!(error.reason, "bad options");
        assert!(!session.closed);
    }
}
