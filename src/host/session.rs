use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use napi::Result;
use wgpu::util::DeviceExt;

use crate::cycles::{portal_count_of, unit_filter_table_words, CYCLES_LUT_WORDS};
use crate::host::accel::{
    build_acceleration_structure, build_empty_cycles_acceleration, create_vertex_buffer, unpack_triangles,
    INSTANCE_RECORD_BYTES, TRIANGLE_FLOATS, TRIANGLE_RECORD_BYTES,
};
use crate::host::dispatch::{next_tile, DispatchPlanner, TileBudgetPlanner, DISPATCH_BUDGET_SECONDS};
use crate::host::disk_pipeline_cache::{CacheEnvironment, DiskPipelineCache, PipelineCacheStatus};
use crate::host::device::{check_buffer_sizes_fit, failure, layout_entry, open_device, run_in_error_scopes, storage_buffer, storage_entry};
use crate::host::film::{image_accumulation_bytes, read_accumulation, read_film_sums, CausticSplat};
use crate::host::textures::upload_scene_buffers;
use crate::{NativeTraceInput, NativeTraceInputV2, ProbeCyclesLobeOptions};

// ---- In-process device and pipeline cache ----
//
// Opening a Vulkan device and compiling SPIR-V pipelines dominates per-call latency.
// We cache both across back-to-back calls in the same Node process.
//
// wgpu 23+ backs Device and Queue with Arc, making them Clone.

/// Most compiled pipelines kept at once. Each scene shape compiles its own specialized kernel, so a long
/// lived process that renders many shapes would otherwise grow without bound.
const MAX_CACHED_PIPELINES: usize = 32;

/// A pipeline cache key: the entry point plus a 64 bit hash of the specialized source, so the cache never
/// holds a second copy of a kernel text that is hundreds of kilobytes long.
pub(crate) type PipelineKey = (String, u64);

pub(crate) fn pipeline_key(entry_point: &str, specialized_source: &str) -> PipelineKey {
    let mut hasher = DefaultHasher::new();
    specialized_source.hash(&mut hasher);
    (entry_point.to_string(), hasher.finish())
}

/// A map that holds at most `capacity` entries and starts over when a new key arrives at capacity.
struct BoundedCache<Value> {
    capacity: usize,
    entries: HashMap<PipelineKey, Value>,
}

impl<Value: Clone> BoundedCache<Value> {
    fn new(capacity: usize) -> Self {
        BoundedCache { capacity, entries: HashMap::new() }
    }

    fn get(&self, key: &PipelineKey) -> Option<Value> {
        self.entries.get(key).cloned()
    }

    fn insert(&mut self, key: PipelineKey, value: Value) {
        if self.entries.len() >= self.capacity && !self.entries.contains_key(&key) {
            self.entries.clear();
        }
        self.entries.insert(key, value);
    }
}

struct CachedDevice {
    device: wgpu::Device,
    queue: wgpu::Queue,
    adapter_name: String,
    backend_name: String,
    features: String,
    /// Set only by the device lost callback; the next call then opens a fresh device and drops everything below.
    device_lost: Arc<AtomicBool>,
    /// What wgpu said when it lost the device, for the error a failed render raises.
    device_error: Arc<Mutex<String>>,
    /// The first validation or out of memory error wgpu reported outside an error scope since a caller last took it.
    /// It does not mark the device lost: the buffers of other sessions on this device are still healthy.
    uncaptured_error: Arc<Mutex<Option<String>>>,
    /// Static 118,848-byte LUT storage buffer for Cycles binding 12.
    lut_buffer: wgpu::Buffer,
    /// Bind group layout for the Cycles kernel (bindings 0..=12).
    cycles_bind_group_layout: wgpu::BindGroupLayout,
    /// Compiled Cycles compute pipelines keyed by entry point and specialized source hash.
    cycles_pipelines: BoundedCache<wgpu::ComputePipeline>,
    /// The driver's pipeline cache and its file, so a new process skips the compile of a kernel variant an earlier one made.
    disk_cache: std::result::Result<Arc<DiskPipelineCache>, PipelineCacheStatus>,
}

static DEVICE_CACHE: OnceLock<Mutex<Option<CachedDevice>>> = OnceLock::new();

fn device_cache() -> &'static Mutex<Option<CachedDevice>> {
    DEVICE_CACHE.get_or_init(|| Mutex::new(None))
}

/// Locks a cache. A panic while the lock was held leaves half updated state, so a poisoned lock is
/// recovered by resetting the cache to empty instead of failing every later call.
fn lock_resetting_when_poisoned<Value>(cache: &Mutex<Option<Value>>) -> MutexGuard<'_, Option<Value>> {
    match cache.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            let mut guard = poisoned.into_inner();
            *guard = None;
            cache.clear_poison();
            guard
        }
    }
}

fn lock_device_cache() -> MutexGuard<'static, Option<CachedDevice>> {
    lock_resetting_when_poisoned(device_cache())
}

/// Number of Node environments (the main thread and worker threads) that loaded the addon and have not shut down yet.
static LIVE_ENVIRONMENTS: AtomicUsize = AtomicUsize::new(0);

/// Called when a Node environment loads the addon.
pub(crate) fn note_environment_loaded() {
    LIVE_ENVIRONMENTS.fetch_add(1, Ordering::SeqCst);
}

/// Called from the environment cleanup hook. The last environment to shut down releases the cached GPU device.
///
/// Why this exists (issue #1136): the cache lives in a static, and statics are never dropped, so the Vulkan device stayed
/// open until the process called `exit()`. On Linux with the NVIDIA driver, the exit handlers of its libEGL_nvidia then
/// `dlclose` driver libraries while the driver's own worker threads (`[vkps] Update`, `[vkcf] Analysis`, `[vkrt] Analysis`,
/// created for the open device) were still running code in them. A thread that ran in an unloaded library died with
/// SIGSEGV after all work had finished (17 of 40 runs of a one-render script on the box). Destroying the device before `exit()`
/// makes the driver stop those threads while its libraries are still mapped. Sessions that are still alive keep their own
/// clones; their finalizers run during the same environment teardown and free the rest.
pub(crate) fn note_environment_closing() {
    let remaining = LIVE_ENVIRONMENTS.fetch_sub(1, Ordering::SeqCst).saturating_sub(1);
    if remaining == 0 {
        release_cached_device();
    }
}

fn release_cached_device() {
    let released = lock_device_cache().take();
    if let Some(cached) = released {
        // Wait for submitted work first so the driver has nothing in flight when the device is destroyed.
        let _ = cached.device.poll(wgpu::PollType::wait_indefinitely());
        drop(cached);
    }
}

/// Drops the cached device without waiting on it, so the next call opens a fresh one. Used after a panic, when the device
/// may be mid submit or mid readback and a wait could hang. Sessions still open keep their own clones.
pub(crate) fn discard_cached_device() {
    let discarded = lock_device_cache().take();
    drop(discarded);
}

/// Returns cloned device/queue/metadata from the cache, opening once per process.
/// When the device was lost the cache is dropped and a fresh device is opened.
pub(crate) fn get_cached_device() -> Result<(wgpu::Device, wgpu::Queue, String, String, String)> {
    let mut guard = lock_device_cache();
    let was_lost = guard.as_ref().is_some_and(|cached| cached.device_lost.load(Ordering::SeqCst));
    if was_lost {
        *guard = None;
    }
    if guard.is_none() {
        let (device, queue, adapter_info) = open_device()?;
        let device_lost = Arc::new(AtomicBool::new(false));
        let lost_flag = Arc::clone(&device_lost);
        let device_error = Arc::new(Mutex::new(String::new()));
        let lost_message = Arc::clone(&device_error);
        device.set_device_lost_callback(move |reason, message| {
            if let Ok(mut stored) = lost_message.lock() {
                *stored = format!("{reason:?}: {message}");
            }
            lost_flag.store(true, Ordering::SeqCst);
        });
        // The default handler panics; keep the first report so the call that caused it can raise a readable error.
        let uncaptured_error = Arc::new(Mutex::new(None));
        let error_slot = Arc::clone(&uncaptured_error);
        device.on_uncaptured_error(Arc::new(move |error: wgpu::Error| store_first_error(&error_slot, &error.to_string())));
        let mut lut_words: Vec<u32> = CYCLES_LUT_WORDS.to_vec();
        lut_words.extend(unit_filter_table_words());
        let lut_bytes: &[u8] = bytemuck::cast_slice(&lut_words);
        let lut_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("cycles LUT binding 12"),
            contents: lut_bytes,
            usage: wgpu::BufferUsages::STORAGE,
        });
        let cycles_bind_group_layout = create_cycles_bind_group_layout(&device);
        let has_ray_query = device.features().contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY);
        let disk_cache = DiskPipelineCache::open(&device, &adapter_info, &CacheEnvironment::from_process()).map(Arc::new);
        *guard = Some(CachedDevice {
            device,
            queue,
            adapter_name: adapter_info.name,
            backend_name: format!("{:?}", adapter_info.backend),
            features: if has_ray_query { "EXPERIMENTAL_RAY_QUERY".to_string() } else { String::new() },
            device_lost,
            device_error,
            uncaptured_error,
            lut_buffer,
            cycles_bind_group_layout,
            cycles_pipelines: BoundedCache::new(MAX_CACHED_PIPELINES),
            disk_cache,
        });
    }
    let cached = guard.as_ref().unwrap();
    Ok((
        cached.device.clone(),
        cached.queue.clone(),
        cached.adapter_name.clone(),
        cached.backend_name.clone(),
        cached.features.clone(),
    ))
}

/// Longest error text kept from wgpu; a validation report can list every buffer of a scene.
const MAX_STORED_ERROR_CHARACTERS: usize = 2000;

/// Stores the first error text in `slot` (capped) and drops later ones, which usually repeat the first.
fn store_first_error(slot: &Mutex<Option<String>>, message: &str) {
    if let Ok(mut stored) = slot.lock() {
        if stored.is_none() {
            *stored = Some(message.chars().take(MAX_STORED_ERROR_CHARACTERS).collect());
        }
    }
}

/// What the device callbacks fill in: the lost flag, the lost message and the first uncaptured error.
struct CachedDeviceReports {
    pipeline_cache: &'static str,
    device_lost: Arc<AtomicBool>,
    device_error: Arc<Mutex<String>>,
    uncaptured_error: Arc<Mutex<Option<String>>>,
}

fn cached_device_reports() -> Result<CachedDeviceReports> {
    let guard = lock_device_cache();
    match guard.as_ref() {
        Some(cached) => Ok(CachedDeviceReports {
            pipeline_cache: match &cached.disk_cache {
                Ok(disk) => disk.status.as_report(),
                Err(status) => status.as_report(),
            },
            device_lost: Arc::clone(&cached.device_lost),
            device_error: Arc::clone(&cached.device_error),
            uncaptured_error: Arc::clone(&cached.uncaptured_error),
        }),
        None => Err(cache_was_reset_failure()),
    }
}

fn cache_was_reset_failure() -> napi::Error {
    failure("The GPU device was reset while the scene was being prepared. Run the render again.")
}

/// Looks up or compiles and caches a Cycles `ComputePipeline` for `(entry_point, specialized_source)`.
fn get_or_compile_cycles_pipeline(entry_point: &str, specialized_source: String) -> Result<wgpu::ComputePipeline> {
    get_or_compile_cycles_pipeline_on(None, entry_point, specialized_source)
}

/// As `get_or_compile_cycles_pipeline`, for a caller that holds buffers on one device. `expected_device` is that device's
/// lost flag: when the cache has since moved to another device the call fails instead of returning a pipeline that
/// does not belong to the caller's device.
pub(crate) fn get_or_compile_cycles_pipeline_on(
    expected_device: Option<&Arc<AtomicBool>>,
    entry_point: &str,
    specialized_source: String,
) -> Result<wgpu::ComputePipeline> {
    let key = pipeline_key(entry_point, &specialized_source);
    let disk_cache = {
        let guard = lock_device_cache();
        let cached = guard.as_ref().ok_or_else(cache_was_reset_failure)?;
        check_same_device(cached, expected_device)?;
        if let Some(existing) = cached.cycles_pipelines.get(&key) {
            return Ok(existing);
        }
        cached.disk_cache.as_ref().ok().map(Arc::clone)
    };
    let compiled = with_cycles_cache_on(expected_device, |device, _queue, layout, _lut| {
        compile_compute_pipeline_with_cache(
            device,
            specialized_source,
            entry_point,
            layout,
            disk_cache.as_ref().map(|disk| &disk.cache),
        )
    })??;
    if let Some(disk) = &disk_cache {
        disk.store();
    }
    let mut guard = lock_device_cache();
    // Another thread may have replaced a lost device while this one compiled; a pipeline of the old device must not enter the new cache.
    let cached = guard.as_mut().ok_or_else(cache_was_reset_failure)?;
    check_same_device(cached, expected_device)?;
    cached.cycles_pipelines.insert(key, compiled.clone());
    Ok(compiled)
}

fn check_same_device(cached: &CachedDevice, expected_device: Option<&Arc<AtomicBool>>) -> Result<()> {
    check_same_device_flag(&cached.device_lost, expected_device)
}

/// The lost flag identifies a device: a caller that expects one device fails when the cache holds another.
fn check_same_device_flag(cached_flag: &Arc<AtomicBool>, expected_device: Option<&Arc<AtomicBool>>) -> Result<()> {
    match expected_device {
        Some(expected) if !Arc::ptr_eq(cached_flag, expected) => Err(failure(
            "The GPU device this session was created on has been replaced. Close the session and create a new one.",
        )),
        _ => Ok(()),
    }
}

/// Returns the cached Cycles bind group layout and LUT buffer, with cloned device/queue.
/// Fails when the cache was reset since `get_cached_device` succeeded (device loss or a poisoned lock).
fn with_cycles_cache<F, T>(f: F) -> Result<T>
where
    F: FnOnce(&wgpu::Device, &wgpu::Queue, &wgpu::BindGroupLayout, &wgpu::Buffer) -> T,
{
    with_cycles_cache_on(None, f)
}

/// As `with_cycles_cache`, failing when the cache no longer holds the device whose lost flag is `expected_device`.
pub(crate) fn with_cycles_cache_on<F, T>(expected_device: Option<&Arc<AtomicBool>>, f: F) -> Result<T>
where
    F: FnOnce(&wgpu::Device, &wgpu::Queue, &wgpu::BindGroupLayout, &wgpu::Buffer) -> T,
{
    let guard = lock_device_cache();
    let cached = guard.as_ref().ok_or_else(cache_was_reset_failure)?;
    check_same_device(cached, expected_device)?;
    Ok(f(&cached.device, &cached.queue, &cached.cycles_bind_group_layout, &cached.lut_buffer))
}

/// The cached device with everything a Cycles session needs to know about it. The loss flag identifies the device: two
/// contexts with the same flag (`Arc::ptr_eq`) share one device.
pub(crate) struct CyclesDeviceContext {
    pub(crate) device: wgpu::Device,
    pub(crate) queue: wgpu::Queue,
    pub(crate) adapter_name: String,
    pub(crate) backend_name: String,
    pub(crate) features: String,
    /// What the on-disk pipeline cache did when the device opened: "off", "unsupported", "cold" or "warm".
    pub(crate) pipeline_cache: &'static str,
    pub(crate) device_lost: Arc<AtomicBool>,
    pub(crate) device_error: Arc<Mutex<String>>,
    pub(crate) uncaptured_error: Arc<Mutex<Option<String>>>,
}

pub(crate) fn get_cycles_device_context() -> Result<CyclesDeviceContext> {
    let (device, queue, adapter_name, backend_name, features) = get_cached_device()?;
    let reports = cached_device_reports()?;
    Ok(CyclesDeviceContext {
        device,
        queue,
        adapter_name,
        backend_name,
        features,
        pipeline_cache: reports.pipeline_cache,
        device_lost: reports.device_lost,
        device_error: reports.device_error,
        uncaptured_error: reports.uncaptured_error,
    })
}

const PARAMETER_BYTES: usize = 16 * 16;
const VOLUME_DENSITY_BYTE_OFFSET: usize = 51 * 4;
const SUBSURFACE_OFFSET_BYTE_OFFSET: usize = 60 * 4;
const SAMPLE_INDEX_BYTE_OFFSET: u64 = 43 * 4;
const SAMPLES_PER_WAIT: u32 = 4;

pub(crate) const KERNEL_PARAMS_V2_BYTES: usize = 336;
const FORMAT_V2_MAGIC: u32 = 0x36375054;
const FORMAT_V2_VERSION: u32 = 2;
const MATERIAL_RECORD_BYTES: usize = 256;
const EMISSIVE_TRIANGLE_RECORD_BYTES: usize = 96;
const LIGHT_RECORD_BYTES: usize = 128;
const LIGHT_TREE_NODE_BYTES: usize = 64;
const LIGHT_TREE_EMITTER_BYTES: usize = 32;
/// Buffers bound at 2..=10; the light tree emitter and light-to-tree buffers follow them for bindings 13 and 14.
const CYCLES_SCENE_BUFFER_COUNT: usize = 9;
const TEXTURE_DESCRIPTOR_BYTES: usize = 32;
const CYCLES_SAMPLE_OFFSET_BYTE_OFFSET: u64 = 16;
/// Byte offset of `tile_origin` in `KernelParamsV2` (two u32: the pixel column and row of the tile's first pixel).
const CYCLES_TILE_ORIGIN_BYTE_OFFSET: u64 = 312;
const LOBE_PROBE_WORKGROUP_SIZE: u32 = 64;
const MAX_COMPUTE_WORKGROUPS_PER_DIMENSION: u64 = 65_535;

/// A device with the scene's acceleration structure built and one compute pipeline bound to it.
pub(crate) struct PreparedScene {
    pub(crate) device: wgpu::Device,
    pub(crate) queue: wgpu::Queue,
    pub(crate) pipeline: wgpu::ComputePipeline,
    pub(crate) bind_group: wgpu::BindGroup,
    pub(crate) accumulation: wgpu::Buffer,
    pub(crate) parameters: wgpu::Buffer,
    pub(crate) uncaptured_error: Arc<Mutex<Option<String>>>,
    pub(crate) adapter_name: String,
    pub(crate) backend_name: String,
    pub(crate) features: String,
    pub(crate) setup_seconds: f64,
    pub(crate) compile_seconds: f64,
    pub(crate) upload_seconds: f64,
    pub(crate) acceleration_build_seconds: f64,
    // The bind group keeps the buffers and the structure alive; holding them here makes that visible.
    pub(crate) _buffers: Vec<wgpu::Buffer>,
    pub(crate) _tlas: wgpu::Tlas,
}

/// Everything one run of Cycles dispatches touches, borrowed from the session that owns it.
pub(crate) struct CyclesDispatchTarget<'a> {
    pub(crate) device: &'a wgpu::Device,
    pub(crate) queue: &'a wgpu::Queue,
    pub(crate) pipeline: &'a wgpu::ComputePipeline,
    pub(crate) bind_group: &'a wgpu::BindGroup,
    pub(crate) parameters: &'a wgpu::Buffer,
    pub(crate) accumulation: &'a wgpu::Buffer,
    /// Set when the frame light traces caustics: the splat buffer is read back and added to the radiance.
    pub(crate) caustics: Option<CausticSplat<'a>>,
    pub(crate) device_lost: &'a AtomicBool,
    pub(crate) device_error: &'a Mutex<String>,
    pub(crate) uncaptured_error: &'a Mutex<Option<String>>,
}

/// What one kind of job adds to the shared scene setup: the kernel text, its entry point, the accumulation size and the
/// extra read only buffers bound after the accumulation (bindings 9 and up).
pub(crate) struct JobShape<'a> {
    pub(crate) source: String,
    pub(crate) entry_point: &'a str,
    pub(crate) rewrite_specialization_flags: bool,
    pub(crate) accumulation_bytes: u64,
    pub(crate) extra_buffers: Vec<(&'a str, Vec<u8>)>,
}

fn specialize_legacy_kernel(source: &str, parameter_bytes: &[u8]) -> String {
    // Fog and subsurface scattering compile in only for a scene that uses them: the legacy kernel declares both as false constants.
    let fog_density_bytes: [u8; 4] = parameter_bytes[VOLUME_DENSITY_BYTE_OFFSET..VOLUME_DENSITY_BYTE_OFFSET + 4]
        .try_into()
        .unwrap();
    let subsurface_offset_bytes: [u8; 4] = parameter_bytes[SUBSURFACE_OFFSET_BYTE_OFFSET..SUBSURFACE_OFFSET_BYTE_OFFSET + 4]
        .try_into()
        .unwrap();
    let fog_density = f32::from_le_bytes(fog_density_bytes);
    let subsurface_offset = u32::from_le_bytes(subsurface_offset_bytes);
    source
        .replace("const HAS_VOLUME: bool = false;", &format!("const HAS_VOLUME: bool = {};", fog_density > 0.0))
        .replace("const HAS_SUBSURFACE: bool = false;", &format!("const HAS_SUBSURFACE: bool = {};", subsurface_offset > 0))
}

fn create_bind_group_layout(device: &wgpu::Device, extra_buffer_count: usize) -> wgpu::BindGroupLayout {
    let mut layout_entries = vec![
        layout_entry(
            0,
            wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
        ),
        layout_entry(1, wgpu::BindingType::AccelerationStructure { vertex_return: false }),
    ];
    layout_entries.extend((2..=7).map(|binding| storage_entry(binding, true)));
    layout_entries.push(storage_entry(8, false));
    layout_entries.extend((0..extra_buffer_count + 1).map(|offset| storage_entry(9 + offset as u32, true)));
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("path tracer"),
        entries: &layout_entries,
    })
}

fn create_cycles_bind_group_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    let mut layout_entries = vec![
        layout_entry(
            0,
            wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
        ),
        layout_entry(1, wgpu::BindingType::AccelerationStructure { vertex_return: false }),
    ];
    layout_entries.extend((2..=10).map(|binding| storage_entry(binding, true)));
    layout_entries.push(storage_entry(11, false)); // film_accumulation (read_write)
    layout_entries.push(storage_entry(12, true));  // cycles_lut (read-only: static LUTs, then the two pixel filter tables)
    layout_entries.push(storage_entry(13, true));  // light_tree_emitters
    layout_entries.push(storage_entry(14, true));  // light_to_tree
    layout_entries.push(storage_entry(15, false)); // caustic_splat (read_write, atomics)
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("cycles path tracer"),
        entries: &layout_entries,
    })
}

pub(crate) fn compile_compute_pipeline(
    device: &wgpu::Device,
    shader_source: String,
    entry_point: &str,
    bind_group_layout: &wgpu::BindGroupLayout,
) -> Result<wgpu::ComputePipeline> {
    compile_compute_pipeline_with_cache(device, shader_source, entry_point, bind_group_layout, None)
}

/// As `compile_compute_pipeline`, with the driver's pipeline cache: a kernel the cache holds skips the driver compile.
pub(crate) fn compile_compute_pipeline_with_cache(
    device: &wgpu::Device,
    shader_source: String,
    entry_point: &str,
    bind_group_layout: &wgpu::BindGroupLayout,
    pipeline_cache: Option<&wgpu::PipelineCache>,
) -> Result<wgpu::ComputePipeline> {
    let error_scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("path tracer"),
        source: wgpu::ShaderSource::Wgsl(shader_source.into()),
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("path tracer"),
        bind_group_layouts: &[Some(bind_group_layout)],
        immediate_size: 0,
    });
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("path tracer"),
        layout: Some(&pipeline_layout),
        module: &module,
        entry_point: Some(entry_point),
        compilation_options: Default::default(),
        cache: pipeline_cache,
    });
    if let Some(validation_error) = pollster::block_on(error_scope.pop()) {
        return Err(failure(format!("Could not compile the native kernel: {validation_error}")));
    }
    Ok(pipeline)
}

fn create_scene_bind_group(
    device: &wgpu::Device,
    bind_group_layout: &wgpu::BindGroupLayout,
    parameters: &wgpu::Buffer,
    tlas: &wgpu::Tlas,
    buffers: &[wgpu::Buffer],
    accumulation: &wgpu::Buffer,
) -> wgpu::BindGroup {
    let mut entries = vec![
        wgpu::BindGroupEntry { binding: 0, resource: parameters.as_entire_binding() },
        wgpu::BindGroupEntry { binding: 1, resource: tlas.as_binding() },
    ];
    for (offset, buffer) in buffers[..6].iter().enumerate() {
        entries.push(wgpu::BindGroupEntry {
            binding: 2 + offset as u32,
            resource: buffer.as_entire_binding(),
        });
    }
    entries.push(wgpu::BindGroupEntry {
        binding: 8,
        resource: accumulation.as_entire_binding(),
    });
    for (offset, buffer) in buffers[6..].iter().enumerate() {
        entries.push(wgpu::BindGroupEntry {
            binding: 9 + offset as u32,
            resource: buffer.as_entire_binding(),
        });
    }
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("path tracer"),
        layout: bind_group_layout,
        entries: &entries,
    })
}

pub(crate) fn create_cycles_bind_group(
    device: &wgpu::Device,
    bind_group_layout: &wgpu::BindGroupLayout,
    parameters: &wgpu::Buffer,
    tlas: &wgpu::Tlas,
    buffers: &[wgpu::Buffer],
    accumulation: &wgpu::Buffer,
    lut_buffer: &wgpu::Buffer,
    caustic_splat: &wgpu::Buffer,
) -> wgpu::BindGroup {
    let mut entries = vec![
        wgpu::BindGroupEntry { binding: 0, resource: parameters.as_entire_binding() },
        wgpu::BindGroupEntry { binding: 1, resource: tlas.as_binding() },
    ];
    for (offset, buffer) in buffers[..CYCLES_SCENE_BUFFER_COUNT].iter().enumerate() {
        entries.push(wgpu::BindGroupEntry {
            binding: 2 + offset as u32,
            resource: buffer.as_entire_binding(),
        });
    }
    entries.push(wgpu::BindGroupEntry {
        binding: 11,
        resource: accumulation.as_entire_binding(),
    });
    entries.push(wgpu::BindGroupEntry {
        binding: 12,
        resource: lut_buffer.as_entire_binding(),
    });
    for (offset, buffer) in buffers[CYCLES_SCENE_BUFFER_COUNT..].iter().enumerate() {
        entries.push(wgpu::BindGroupEntry {
            binding: 13 + offset as u32,
            resource: buffer.as_entire_binding(),
        });
    }
    entries.push(wgpu::BindGroupEntry {
        binding: 15,
        resource: caustic_splat.as_entire_binding(),
    });
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("cycles path tracer"),
        layout: bind_group_layout,
        entries: &entries,
    })
}

/// Refuses a legacy or texel input whose largest tables do not fit one storage buffer of the device.
fn check_legacy_buffers_fit(
    input: &NativeTraceInput,
    triangle_data: &[f32],
    shape: &JobShape<'_>,
    limits: &wgpu::Limits,
) -> Result<()> {
    let mut tables: Vec<(&str, u64)> = vec![
        ("triangles", triangle_data.len() as u64 * 4),
        ("materials", input.materials.len() as u64 * 4),
        ("lights", input.lights.len() as u64 * 4),
        ("texture atlas", input.atlas.len() as u64 * 4),
        ("film accumulation", shape.accumulation_bytes),
    ];
    for (label, bytes) in &shape.extra_buffers {
        tables.push((*label, bytes.len() as u64));
    }
    check_buffer_sizes_fit(&tables, limits)
}

pub(crate) fn prepare_scene(input: &NativeTraceInput, shape: JobShape) -> Result<PreparedScene> {
    let setup_started = Instant::now();
    let triangle_count = input.triangle_count as usize;
    if triangle_count == 0 || input.triangles.len() < triangle_count * TRIANGLE_FLOATS {
        return Err(failure("The triangle table must hold triangle_count triangles of 9 texels."));
    }
    let triangle_data: &[f32] = &input.triangles[..triangle_count * TRIANGLE_FLOATS];
    if input.parameters.len() != PARAMETER_BYTES {
        return Err(failure("The parameter block must be 256 bytes."));
    }
    // The cached device has the uncaptured error handler; a fresh one would panic and abort Node on a rejected buffer.
    let (device, queue, adapter_name, backend_name, features) = get_cached_device()?;
    check_legacy_buffers_fit(input, triangle_data, &shape, &device.limits())?;
    let setup_seconds = setup_started.elapsed().as_secs_f64();

    let compile_started = Instant::now();
    let shader_source = if shape.rewrite_specialization_flags {
        specialize_legacy_kernel(&shape.source, &input.parameters)
    } else {
        shape.source
    };
    let bind_group_layout = create_bind_group_layout(&device, shape.extra_buffers.len());
    let pipeline = compile_compute_pipeline(&device, shader_source, shape.entry_point, &bind_group_layout)?;
    let compile_seconds = compile_started.elapsed().as_secs_f64();

    let upload_started = Instant::now();
    let unpacked = unpack_triangles(triangle_data, &input.materials, triangle_count);
    let uploaded_and_vertices = run_in_error_scopes(&device, "uploading the scene", || {
        let vertex_buffer = create_vertex_buffer(&device, &unpacked.vertices);
        let uploaded = upload_scene_buffers(
            &device,
            input,
            triangle_data,
            &unpacked.slot_map,
            unpacked.opaque_count,
            shape.accumulation_bytes,
            &shape.extra_buffers,
        );
        (vertex_buffer, uploaded)
    })?;
    let (vertex_buffer, uploaded) = uploaded_and_vertices;
    let upload_seconds = upload_started.elapsed().as_secs_f64();

    let build_started = Instant::now();
    let tlas = run_in_error_scopes(&device, "building the acceleration structure", || {
        build_acceleration_structure(&device, &queue, &vertex_buffer, triangle_count, unpacked.opaque_count)
    })?;
    let acceleration_build_seconds = build_started.elapsed().as_secs_f64();

    let bind_group = create_scene_bind_group(
        &device,
        &bind_group_layout,
        &uploaded.parameters,
        &tlas,
        &uploaded.buffers,
        &uploaded.accumulation,
    );
    Ok(PreparedScene {
        device,
        queue,
        pipeline,
        bind_group,
        accumulation: uploaded.accumulation,
        parameters: uploaded.parameters,
        uncaptured_error: cached_device_reports()?.uncaptured_error,
        adapter_name,
        backend_name,
        features,
        setup_seconds,
        compile_seconds,
        upload_seconds,
        acceleration_build_seconds,
        _buffers: uploaded.buffers,
        _tlas: tlas,
    })
}

/// Runs every sample over `groups` workgroups and copies the accumulation back. `max_seconds` bounds the run: past it the
/// trace stops with an error instead of finishing, checked each time the CPU waits for the card.
pub(crate) fn trace_samples(
    prepared: &PreparedScene,
    samples: u32,
    groups: (u32, u32),
    accumulation_bytes: u64,
    max_seconds: Option<f64>,
) -> Result<(Vec<f32>, f64)> {
    let trace_started = Instant::now();
    let device = &prepared.device;
    let queue = &prepared.queue;
    // An error reported before this trace belongs to an earlier job.
    let _ = take_uncaptured_error(&prepared.uncaptured_error);
    for sample_index in 0..samples {
        queue.write_buffer(&prepared.parameters, SAMPLE_INDEX_BYTE_OFFSET, &sample_index.to_le_bytes());
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("sample"),
        });
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: None,
                timestamp_writes: None,
            });
            pass.set_pipeline(&prepared.pipeline);
            pass.set_bind_group(0, &prepared.bind_group, &[]);
            pass.dispatch_workgroups(groups.0, groups.1, 1);
        }
        queue.submit(Some(encoder.finish()));
        if (sample_index + 1) % SAMPLES_PER_WAIT == 0 {
            let _ = device.poll(wgpu::PollType::wait_indefinitely());
            fail_if_gpu_rejected_render(&prepared.uncaptured_error)?;
            if let Some(limit) = max_seconds {
                if trace_started.elapsed().as_secs_f64() > limit {
                    return Err(failure(format!(
                        "The native trace passed its time limit of {limit} s after {} of {samples} samples.",
                        sample_index + 1
                    )));
                }
            }
        }
    }
    let sums = read_accumulation(device, queue, &prepared.accumulation, accumulation_bytes);
    fail_if_gpu_rejected_render(&prepared.uncaptured_error)?;
    let sums = sums?;
    Ok((sums, trace_started.elapsed().as_secs_f64()))
}

pub(crate) fn validate_kernel_params_v2(parameter_bytes: &[u8]) -> Result<()> {
    if parameter_bytes.len() != KERNEL_PARAMS_V2_BYTES {
        return Err(failure(format!(
            "KernelParamsV2 must be {KERNEL_PARAMS_V2_BYTES} bytes, got {}.",
            parameter_bytes.len()
        )));
    }
    let magic = u32::from_le_bytes(parameter_bytes[0..4].try_into().unwrap());
    if magic != FORMAT_V2_MAGIC {
        return Err(failure(format!(
            "Invalid KernelParamsV2 magic 0x{magic:08x}: expected 0x{FORMAT_V2_MAGIC:08x}."
        )));
    }
    let version = u32::from_le_bytes(parameter_bytes[4..8].try_into().unwrap());
    if version != FORMAT_V2_VERSION {
        return Err(failure(format!(
            "Unsupported KernelParamsV2 format_version {version}: expected {FORMAT_V2_VERSION}."
        )));
    }
    Ok(())
}

pub(crate) fn validate_record_buffer(label: &str, bytes: &[u8], count: u32, stride: usize) -> Result<()> {
    let minimum_bytes = (count.max(1) as usize) * stride;
    if bytes.len() < minimum_bytes || bytes.len() % stride != 0 {
        return Err(failure(format!(
            "FORMAT-v2 {label} buffer must be a multiple of {stride} bytes and at least {minimum_bytes} bytes for count {count}, got {} bytes.",
            bytes.len()
        )));
    }
    Ok(())
}

/// The portals are the last records of the lights table, after the `light_count` emitters, and the kernel reads them by the
/// portal count of the parameter block. A table that is shorter than both counts would make the kernel read past its end.
pub(crate) fn check_lights_hold_portals(lights: &[u8], light_count: u32, portal_count: u32) -> Result<()> {
    let record_count = (lights.len() / LIGHT_RECORD_BYTES) as u64;
    let needed = light_count as u64 + portal_count as u64;
    if record_count < needed {
        return Err(failure(format!(
            "kernelParams claims {portal_count} light portals after {light_count} lights, but the lights buffer holds {record_count} records and needs {needed}. Pack the lights and kernelParams together with buildNativeInputV2."
        )));
    }
    Ok(())
}

/// Byte offset of `kernel_flags` in `KernelParamsV2` and its light-tree bit (`KERNEL_FLAG_USE_LIGHT_TREE` in pack-input-v2.mjs).
const KERNEL_PARAMS_KERNEL_FLAGS_BYTE: usize = 32;
const KERNEL_FLAG_USE_LIGHT_TREE: u32 = 1;

/// Refuses kernel parameters that switch the light tree on for an input that carries tree nodes but no emitter tables.
pub(crate) fn validate_light_tree_flag_has_tables(
    kernel_params: &[u8],
    light_tree_node_count: u32,
    has_emitter_tables: bool,
) -> Result<()> {
    let tree_flag_set = kernel_params
        .get(KERNEL_PARAMS_KERNEL_FLAGS_BYTE..KERNEL_PARAMS_KERNEL_FLAGS_BYTE + 4)
        .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) & KERNEL_FLAG_USE_LIGHT_TREE != 0)
        .unwrap_or(false);
    if tree_flag_set && light_tree_node_count > 0 && !has_emitter_tables {
        return Err(failure(
            "The light-tree kernel flag is set and the input has light tree nodes, but lightTreeEmitters, lightTreeEmitterCount and lightToTree are missing. Repack the scene with buildNativeInputV2.",
        ));
    }
    Ok(())
}

/// The emitter table and the emitter-to-slot table come together or not at all, and the slot table must cover
/// every analytic light and emissive triangle of the input.
pub(crate) fn validate_light_tree_tables(input: &NativeTraceInputV2) -> Result<()> {
    let (emitters, emitter_count, light_to_tree) = match (
        &input.light_tree_emitters,
        input.light_tree_emitter_count,
        &input.light_to_tree,
    ) {
        (None, None, None) => {
            return validate_light_tree_flag_has_tables(&input.kernel_params, input.light_tree_node_count, false);
        }
        (Some(emitters), Some(emitter_count), Some(light_to_tree)) => (emitters, emitter_count, light_to_tree),
        _ => {
            return Err(failure(
                "lightTreeEmitters, lightTreeEmitterCount and lightToTree must all be present or all absent. Pack them together with buildNativeInputV2.",
            ))
        }
    };
    validate_record_buffer("lightTreeEmitters", emitters, emitter_count, LIGHT_TREE_EMITTER_BYTES)?;
    let unified_count = input.light_count as u64 + input.emissive_triangle_count as u64;
    if emitter_count as u64 != unified_count {
        return Err(failure(format!(
            "lightTreeEmitterCount is {emitter_count} but the input has {unified_count} lights and emissive triangles. The tree must hold every emitter once."
        )));
    }
    if (light_to_tree.len() as u64) < unified_count.max(1) {
        return Err(failure(format!(
            "lightToTree holds {} entries, fewer than the {unified_count} emitters of the input.",
            light_to_tree.len()
        )));
    }
    Ok(())
}

/// Refuses a render size or sample count the kernel cannot run.
pub(crate) fn validate_render_extent(width: u32, height: u32, total_samples: u32) -> Result<()> {
    if width == 0 || height == 0 {
        return Err(failure("Trace width and height must both be >= 1."));
    }
    if total_samples == 0 {
        return Err(failure("Trace samples must be >= 1."));
    }
    Ok(())
}

/// Checks a FORMAT-v2 input before a session uploads it: schema, parameter block and the size of every table.
pub(crate) fn validate_cycles_input(input: &NativeTraceInputV2) -> Result<()> {
    if input.schema_version != FORMAT_V2_VERSION {
        return Err(failure(format!(
            "Invalid FORMAT-v2 input schemaVersion {}: expected {FORMAT_V2_VERSION}.",
            input.schema_version
        )));
    }
    validate_kernel_params_v2(&input.kernel_params)?;
    validate_record_buffer("instances", &input.instances, input.instance_count, INSTANCE_RECORD_BYTES)?;
    validate_record_buffer("triangles", &input.triangles, input.triangle_count, TRIANGLE_RECORD_BYTES)?;
    validate_record_buffer("materials", &input.materials, input.material_count, MATERIAL_RECORD_BYTES)?;
    validate_record_buffer(
        "emissiveTriangles",
        &input.emissive_triangles,
        input.emissive_triangle_count,
        EMISSIVE_TRIANGLE_RECORD_BYTES,
    )?;
    validate_record_buffer("lights", &input.lights, input.light_count, LIGHT_RECORD_BYTES)?;
    check_lights_hold_portals(&input.lights, input.light_count, portal_count_of(&input.kernel_params))?;
    validate_record_buffer(
        "lightTreeNodes",
        &input.light_tree_nodes,
        input.light_tree_node_count,
        LIGHT_TREE_NODE_BYTES,
    )?;
    validate_record_buffer(
        "textureDescriptors",
        &input.texture_descriptors,
        input.texture_count,
        TEXTURE_DESCRIPTOR_BYTES,
    )?;
    validate_light_tree_tables(input)
}

/// How `trace_cycles_samples` splits the samples into dispatches.
#[derive(Clone, Copy)]
pub(crate) enum DispatchPlan {
    /// Every dispatch draws this many samples, as the caller asked.
    Fixed(u32),
    /// Each dispatch is sized from the time of the last so none runs past the time budget; no batch is larger than `largest_batch`.
    TimeBudget { largest_batch: u32 },
    /// Each dispatch covers a tile of pixels and a number of samples sized from the time of the last so none runs past
    /// `budget_seconds`, with one submission in flight at a time; no batch is larger than `largest_batch`.
    TileBudget { budget_seconds: f64, largest_batch: u32, width: u32, height: u32 },
}

pub(crate) struct CyclesTrace {
    pub(crate) sums: Vec<f32>,
    pub(crate) traced_seconds: f64,
    /// The most samples one dispatch drew.
    pub(crate) largest_batch: u32,
    /// The longest single dispatch; only measured when the dispatches are sized by time.
    pub(crate) longest_dispatch_seconds: Option<f64>,
    /// How many dispatches the samples were drawn in.
    pub(crate) dispatch_count: u32,
    /// The pixels inside the image of the smallest and the largest tile one dispatch covered; only measured with a tile budget.
    pub(crate) smallest_tile_pixels: Option<u64>,
    pub(crate) largest_tile_pixels: Option<u64>,
}

/// Takes the first error wgpu reported outside any error scope, leaving the slot empty for the next job.
pub(crate) fn take_uncaptured_error(slot: &Mutex<Option<String>>) -> Option<String> {
    slot.lock().ok().and_then(|mut stored| stored.take())
}

/// Stops with the stored text when the GPU rejected a dispatch or bind group of the render, instead of returning the film
/// the rejected work left empty.
fn fail_if_gpu_rejected_render(slot: &Mutex<Option<String>>) -> Result<()> {
    match take_uncaptured_error(slot) {
        Some(reported) => Err(failure(format!(
            "The GPU rejected the render: {reported}. Lower the image size or samples and run the render again."
        ))),
        None => Ok(()),
    }
}

/// Checks a finished dispatch: a lost device first, then an error the device reported outside any error scope.
fn fail_if_dispatch_failed(
    target: &CyclesDispatchTarget<'_>,
    sample_offset: u32,
    batch_samples: u32,
    samples: u32,
) -> Result<()> {
    fail_if_device_lost(target, sample_offset, batch_samples, samples)?;
    fail_if_gpu_rejected_render(target.uncaptured_error)
}

/// Raises the error for a lost device, naming the dispatch that was running and how to lower the work per dispatch.
fn fail_if_device_lost(
    target: &CyclesDispatchTarget<'_>,
    sample_offset: u32,
    batch_samples: u32,
    samples: u32,
) -> Result<()> {
    if !target.device_lost.load(Ordering::SeqCst) {
        return Ok(());
    }
    let detail = target.device_error.lock().map(|stored| stored.clone()).unwrap_or_default();
    let smaller_batch = (batch_samples / 2).max(1);
    Err(failure(format!(
        "The GPU device was lost during the render, while drawing samples {sample_offset} to {} of {samples} in one dispatch of \
         {batch_samples} samples ({}). The driver resets a GPU when a single dispatch runs too long. Lower the work per dispatch: \
         pass samplesPerDispatch {smaller_batch} or less, or leave it unset so the render splits itself into dispatches of \
         about {DISPATCH_BUDGET_SECONDS} s, or lower the samples or the resolution. Then run the render again.",
        sample_offset + batch_samples,
        if detail.is_empty() { "no detail from the driver".to_string() } else { detail },
    )))
}

/// Draws `samples` samples numbered `first_sample` onwards, adding them to what the film already holds. A one-shot render
/// and the first call of a progressive film start at sample 0.
pub(crate) fn trace_cycles_samples(
    target: &CyclesDispatchTarget<'_>,
    first_sample: u32,
    samples: u32,
    plan: DispatchPlan,
    groups: (u32, u32),
    accumulation_bytes: u64,
    max_seconds: Option<f64>,
) -> Result<CyclesTrace> {
    if let DispatchPlan::TileBudget { budget_seconds, largest_batch, width, height } = plan {
        let budget = TileBudget { seconds: budget_seconds, largest_batch, width, height };
        return trace_cycles_tiles(target, first_sample, samples, budget, accumulation_bytes, max_seconds);
    }
    let trace_started = Instant::now();
    let device = target.device;
    let queue = target.queue;
    // An error reported before this render belongs to an earlier job.
    let _ = take_uncaptured_error(target.uncaptured_error);
    let mut planner = match plan {
        DispatchPlan::TimeBudget { largest_batch } => Some(DispatchPlanner::new(DISPATCH_BUDGET_SECONDS, largest_batch)),
        DispatchPlan::Fixed(_) | DispatchPlan::TileBudget { .. } => None,
    };
    let end_sample = first_sample + samples;
    let mut sample_offset = first_sample;
    let mut dispatch_count = 0u32;
    let mut largest_batch = 0u32;
    let mut longest_dispatch_seconds: Option<f64> = None;

    while sample_offset < end_sample {
        let remaining_samples = end_sample - sample_offset;
        let batch_samples = match (&planner, plan) {
            (Some(planner), _) => planner.next_batch(remaining_samples),
            (None, DispatchPlan::Fixed(step)) => remaining_samples.min(step.max(1)),
            (None, DispatchPlan::TimeBudget { .. }) => unreachable!("a time budget always has a planner"),
            (None, DispatchPlan::TileBudget { .. }) => unreachable!("a tile budget returned before this loop"),
        };
        largest_batch = largest_batch.max(batch_samples);
        let dispatch_started = Instant::now();
        let mut dispatch_words = [0u8; 8];
        dispatch_words[0..4].copy_from_slice(&sample_offset.to_le_bytes());
        dispatch_words[4..8].copy_from_slice(&batch_samples.to_le_bytes());
        queue.write_buffer(target.parameters, CYCLES_SAMPLE_OFFSET_BYTE_OFFSET, &dispatch_words);
        // A whole-image dispatch starts at the origin, whatever the uploaded block carries in these words.
        queue.write_buffer(target.parameters, CYCLES_TILE_ORIGIN_BYTE_OFFSET, &[0u8; 8]);

        submit_cycles_dispatch(target, groups);

        let dispatch_offset = sample_offset;
        sample_offset += batch_samples;
        dispatch_count += 1;
        // A planned render waits for every dispatch to time it. A fixed one, when no time limit is set, polls every 4
        // dispatches (excluding the final batch, which `read_accumulation` waits on directly) to drain staging belts
        // without stalling each batch.
        let should_poll = if planner.is_some() {
            true
        } else if max_seconds.is_some() {
            dispatch_count % SAMPLES_PER_WAIT == 0 || sample_offset >= end_sample
        } else {
            sample_offset < end_sample && dispatch_count % SAMPLES_PER_WAIT == 0
        };
        if should_poll {
            let _ = device.poll(wgpu::PollType::wait_indefinitely());
            fail_if_dispatch_failed(target, dispatch_offset, batch_samples, end_sample)?;
            if let Some(planner) = planner.as_mut() {
                let dispatch_seconds = dispatch_started.elapsed().as_secs_f64();
                planner.record(batch_samples, dispatch_seconds);
                longest_dispatch_seconds = Some(longest_dispatch_seconds.map_or(dispatch_seconds, |longest| longest.max(dispatch_seconds)));
            }
            if let Some(limit) = max_seconds {
                if trace_started.elapsed().as_secs_f64() > limit {
                    return Err(failure(format!(
                        "The native trace passed its time limit of {limit} s after {sample_offset} of {end_sample} samples."
                    )));
                }
            }
        }
    }

    let sums = read_film_sums(device, queue, target.accumulation, accumulation_bytes, target.caustics.as_ref());
    fail_if_dispatch_failed(target, end_sample.saturating_sub(largest_batch), largest_batch, end_sample)?;
    Ok(CyclesTrace {
        sums: sums?,
        traced_seconds: trace_started.elapsed().as_secs_f64(),
        largest_batch,
        longest_dispatch_seconds,
        dispatch_count,
        smallest_tile_pixels: None,
        largest_tile_pixels: None,
    })
}

/// The settings of a tile budget: the longest one dispatch may run, the most samples it may draw, and the image size.
struct TileBudget {
    seconds: f64,
    largest_batch: u32,
    width: u32,
    height: u32,
}

/// Like `trace_cycles_samples` with a time budget, but each dispatch covers a tile of pixels as well as a batch of samples,
/// and the host waits for it before it submits the next, so a display on the same GPU gets the queue between dispatches.
/// Pixels never depend on each other and each pixel still takes its samples in order (a sweep draws samples
/// `sample_offset..sample_offset + batch` on every tile before the next sweep begins), so the film is byte-identical to
/// the whole-image dispatches of `trace_cycles_samples`.
fn trace_cycles_tiles(
    target: &CyclesDispatchTarget<'_>,
    first_sample: u32,
    samples: u32,
    budget: TileBudget,
    accumulation_bytes: u64,
    max_seconds: Option<f64>,
) -> Result<CyclesTrace> {
    let trace_started = Instant::now();
    let device = target.device;
    let queue = target.queue;
    let _ = take_uncaptured_error(target.uncaptured_error);
    let mut planner = TileBudgetPlanner::new(budget.seconds, budget.width, budget.height, budget.largest_batch);
    let (grid_columns, grid_rows) = planner.grid();
    let end_sample = first_sample + samples;
    let mut sample_offset = first_sample;
    let mut dispatch_count = 0u32;
    let mut largest_batch = 0u32;
    let mut longest_dispatch_seconds = 0.0f64;
    let mut smallest_tile_pixels = u64::MAX;
    let mut largest_tile_pixels = 0u64;

    while sample_offset < end_sample {
        let batch_samples = planner.sweep_samples(end_sample - sample_offset);
        largest_batch = largest_batch.max(batch_samples);
        let mut dispatch_words = [0u8; 8];
        dispatch_words[0..4].copy_from_slice(&sample_offset.to_le_bytes());
        dispatch_words[4..8].copy_from_slice(&batch_samples.to_le_bytes());
        queue.write_buffer(target.parameters, CYCLES_SAMPLE_OFFSET_BYTE_OFFSET, &dispatch_words);

        let mut cursor = 0u32;
        while cursor < planner.cell_count() {
            let tile = next_tile(cursor, planner.cell_budget(batch_samples), grid_columns, grid_rows);
            cursor += tile.columns * tile.rows;
            let (origin_x, origin_y) = tile.origin_pixels();
            let mut origin_words = [0u8; 8];
            origin_words[0..4].copy_from_slice(&origin_x.to_le_bytes());
            origin_words[4..8].copy_from_slice(&origin_y.to_le_bytes());
            queue.write_buffer(target.parameters, CYCLES_TILE_ORIGIN_BYTE_OFFSET, &origin_words);

            let dispatch_started = Instant::now();
            submit_cycles_dispatch(target, (tile.columns, tile.rows));
            let _ = device.poll(wgpu::PollType::wait_indefinitely());
            let dispatch_seconds = dispatch_started.elapsed().as_secs_f64();
            fail_if_dispatch_failed(target, sample_offset, batch_samples, end_sample)?;

            let tile_pixels = tile.pixel_count(budget.width, budget.height);
            planner.record(tile_pixels * batch_samples as u64, dispatch_seconds);
            dispatch_count += 1;
            longest_dispatch_seconds = longest_dispatch_seconds.max(dispatch_seconds);
            smallest_tile_pixels = smallest_tile_pixels.min(tile_pixels);
            largest_tile_pixels = largest_tile_pixels.max(tile_pixels);
            if let Some(limit) = max_seconds {
                if trace_started.elapsed().as_secs_f64() > limit {
                    return Err(failure(format!(
                        "The native trace passed its time limit of {limit} s after {sample_offset} of {end_sample} samples."
                    )));
                }
            }
        }
        sample_offset += batch_samples;
    }
    // Leave the block at the origin for whoever reads it next; every whole-image dispatch writes it again anyway.
    queue.write_buffer(target.parameters, CYCLES_TILE_ORIGIN_BYTE_OFFSET, &[0u8; 8]);

    let sums = read_film_sums(device, queue, target.accumulation, accumulation_bytes, target.caustics.as_ref());
    fail_if_dispatch_failed(target, end_sample.saturating_sub(largest_batch), largest_batch, end_sample)?;
    Ok(CyclesTrace {
        sums: sums?,
        traced_seconds: trace_started.elapsed().as_secs_f64(),
        largest_batch,
        longest_dispatch_seconds: Some(longest_dispatch_seconds),
        dispatch_count,
        smallest_tile_pixels: Some(smallest_tile_pixels),
        largest_tile_pixels: Some(largest_tile_pixels),
    })
}

/// Encodes and submits one dispatch of `groups` workgroups with the target's pipeline and bind group.
fn submit_cycles_dispatch(target: &CyclesDispatchTarget<'_>, groups: (u32, u32)) {
    let mut encoder = target.device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("cycles sample batch"),
    });
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: None,
            timestamp_writes: None,
        });
        pass.set_pipeline(target.pipeline);
        pass.set_bind_group(0, target.bind_group, &[]);
        pass.dispatch_workgroups(groups.0, groups.1, 1);
    }
    target.queue.submit(Some(encoder.finish()));
}

pub(crate) fn run_cycles_lobe_probe(options: &ProbeCyclesLobeOptions, shader_source: String) -> Result<Vec<f32>> {
    if options.width == 0 || options.height == 0 {
        return Err(failure("probeCyclesLobe width and height must both be >= 1."));
    }
    let total_invocations = (options.width as u64) * (options.height as u64);
    let groups_x = total_invocations.div_ceil(LOBE_PROBE_WORKGROUP_SIZE as u64);
    if groups_x > MAX_COMPUTE_WORKGROUPS_PER_DIMENSION {
        return Err(failure(format!(
            "probeCyclesLobe dispatch requires {groups_x} workgroups in X, exceeding WebGPU/Vulkan limit {MAX_COMPUTE_WORKGROUPS_PER_DIMENSION}."
        )));
    }
    validate_kernel_params_v2(&options.kernel_params)?;
    if options.materials.len() < MATERIAL_RECORD_BYTES || options.materials.len() % MATERIAL_RECORD_BYTES != 0 {
        return Err(failure(format!(
            "probeCyclesLobe materials buffer must be a positive multiple of {MATERIAL_RECORD_BYTES} bytes, got {} bytes.",
            options.materials.len()
        )));
    }
    if let Some(ref descriptors) = options.texture_descriptors {
        if descriptors.is_empty() || descriptors.len() % TEXTURE_DESCRIPTOR_BYTES != 0 {
            return Err(failure(format!(
                "probeCyclesLobe textureDescriptors must be a positive multiple of {TEXTURE_DESCRIPTOR_BYTES} bytes, got {} bytes.",
                descriptors.len()
            )));
        }
    }

    let (device, queue, _, _, _) = get_cached_device()?;
    // The probe uploads a caller's materials, texture descriptors and texel pool, so they meet the same limit check as a scene.
    let texel_pool_bytes = options.texture_texels.as_ref().map_or(0, |words| words.len() as u64 * 4);
    check_buffer_sizes_fit(
        &[
            ("materials", options.materials.len() as u64),
            ("texture descriptors", options.texture_descriptors.as_ref().map_or(0, |bytes| bytes.len() as u64)),
            ("texture pool", texel_pool_bytes),
            ("film accumulation", image_accumulation_bytes(options.width, options.height)),
        ],
        &device.limits(),
    )?;
    let pipeline = get_or_compile_cycles_pipeline("test_lobe_samples", shader_source)?;
    let acceleration = build_empty_cycles_acceleration(&device, &queue);
    let accumulation_bytes = image_accumulation_bytes(options.width, options.height);

    let mut parameter_bytes = options.kernel_params.to_vec();
    parameter_bytes[8..12].copy_from_slice(&options.width.to_le_bytes());
    parameter_bytes[12..16].copy_from_slice(&options.height.to_le_bytes());

    let parameters = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("lobe probe params"),
        contents: &parameter_bytes,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
    });
    let default_descriptors = [0u8; TEXTURE_DESCRIPTOR_BYTES];
    let descriptor_slice: &[u8] = match options.texture_descriptors {
        Some(ref bytes) => bytes,
        None => &default_descriptors,
    };
    let default_texels = [0u32; 4];
    let texel_slice: &[u32] = match options.texture_texels {
        Some(ref words) if !words.is_empty() => words,
        _ => &default_texels,
    };
    let buffers = vec![
        storage_buffer(&device, "dummy instances", &[0u8; INSTANCE_RECORD_BYTES]),
        storage_buffer(&device, "dummy triangles", &[0u8; TRIANGLE_RECORD_BYTES]),
        storage_buffer(&device, "probe materials", &options.materials),
        storage_buffer(&device, "dummy emissive triangles", &[0u8; EMISSIVE_TRIANGLE_RECORD_BYTES]),
        storage_buffer(&device, "dummy lights", &[0u8; LIGHT_RECORD_BYTES]),
        storage_buffer(&device, "dummy light tree", &[0u8; LIGHT_TREE_NODE_BYTES]),
        storage_buffer(&device, "probe texture descriptors", descriptor_slice),
        storage_buffer(&device, "probe texture texels", bytemuck::cast_slice(texel_slice)),
        storage_buffer(&device, "dummy environment texels", &[0u8; 16]),
        storage_buffer(&device, "dummy light tree emitters", &[0u8; LIGHT_TREE_EMITTER_BYTES]),
        storage_buffer(&device, "dummy light to tree", &[0u8; 4]),
    ];
    let accumulation = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("lobe probe accumulation"),
        size: accumulation_bytes,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    // The lobe probe never light traces; the kernel only needs something bound at 15.
    let caustic_splat = storage_buffer(&device, "dummy caustic splat", &[0u8; 16]);
    let bind_group = with_cycles_cache(|_device, _queue, layout, lut| {
        create_cycles_bind_group(
            &device,
            layout,
            &parameters,
            &acceleration.tlas,
            &buffers,
            &accumulation,
            lut,
            &caustic_splat,
        )
    })?;

    let started = Instant::now();
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("lobe probe dispatch"),
    });
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: None,
            timestamp_writes: None,
        });
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &bind_group, &[]);
        pass.dispatch_workgroups(groups_x as u32, 1, 1);
    }
    queue.submit(Some(encoder.finish()));
    let _ = device.poll(wgpu::PollType::wait_indefinitely());
    if let Some(limit) = options.max_seconds {
        if started.elapsed().as_secs_f64() > limit {
            return Err(failure(format!(
                "probeCyclesLobe passed its time limit of {limit} s."
            )));
        }
    }
    read_accumulation(&device, &queue, &accumulation, accumulation_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy_input_with_triangle_floats(triangle_floats: usize) -> NativeTraceInput {
        NativeTraceInput {
            triangles: napi::bindgen_prelude::Float32Array::new(vec![0.0; triangle_floats]),
            triangle_count: 1,
            materials: napi::bindgen_prelude::Float32Array::new(vec![0.0; 16]),
            lights: napi::bindgen_prelude::Float32Array::new(vec![0.0; 16]),
            atlas: napi::bindgen_prelude::Uint32Array::new(vec![0; 4]),
            environment_colors: napi::bindgen_prelude::Float32Array::new(vec![0.0; 4]),
            environment_tables: napi::bindgen_prelude::Float32Array::new(vec![0.0; 4]),
            parameters: napi::bindgen_prelude::Uint8Array::new(vec![0; PARAMETER_BYTES]),
        }
    }

    fn legacy_shape(accumulation_bytes: u64) -> JobShape<'static> {
        JobShape {
            source: String::new(),
            entry_point: "main",
            rewrite_specialization_flags: false,
            accumulation_bytes,
            extra_buffers: vec![("texel points", vec![0u8; 64])],
        }
    }

    #[test]
    fn a_legacy_triangle_table_over_the_binding_limit_is_refused_before_any_buffer_is_made() {
        let limits = wgpu::Limits { max_storage_buffer_binding_size: 1024, ..wgpu::Limits::default() };
        let input = legacy_input_with_triangle_floats(400);
        let message = check_legacy_buffers_fit(&input, &input.triangles, &legacy_shape(16), &limits).unwrap_err().reason;
        assert!(message.contains("The triangles table needs 1600 bytes"), "{message}");
        assert!(message.contains("limit is 1024 bytes"), "{message}");
    }

    #[test]
    fn a_legacy_film_or_texel_buffer_over_the_limit_is_named() {
        let limits = wgpu::Limits { max_storage_buffer_binding_size: 1024, ..wgpu::Limits::default() };
        let input = legacy_input_with_triangle_floats(36);
        let film_message = check_legacy_buffers_fit(&input, &input.triangles, &legacy_shape(4096), &limits).unwrap_err().reason;
        assert!(film_message.contains("The film accumulation table needs 4096 bytes"), "{film_message}");
        assert!(check_legacy_buffers_fit(&input, &input.triangles, &legacy_shape(512), &limits).is_ok());
    }

    #[test]
    fn only_the_first_uncaptured_error_is_kept_and_it_is_capped() {
        let slot = Mutex::new(None);
        store_first_error(&slot, &"x".repeat(MAX_STORED_ERROR_CHARACTERS + 500));
        store_first_error(&slot, "a second error");
        let stored = slot.lock().unwrap().clone().unwrap();
        assert_eq!(stored.chars().count(), MAX_STORED_ERROR_CHARACTERS);
        assert!(!stored.contains("second"));
    }

    #[test]
    fn an_uncaptured_error_does_not_set_the_device_lost_flag() {
        let device_lost = AtomicBool::new(false);
        let slot = Mutex::new(None);
        store_first_error(&slot, "Validation Error: buffer too large");
        assert!(!device_lost.load(Ordering::SeqCst));
        assert!(slot.lock().unwrap().is_some());
    }

    #[test]
    fn a_stored_uncaptured_error_fails_the_render_once_and_names_the_text() {
        let slot = Mutex::new(None);
        assert!(fail_if_gpu_rejected_render(&slot).is_ok());
        store_first_error(&slot, "Validation Error: bind group rejected");
        let message = fail_if_gpu_rejected_render(&slot).unwrap_err().reason;
        assert!(message.contains("The GPU rejected the render: Validation Error: bind group rejected"), "{message}");
        assert!(message.contains("Lower the image size or samples"), "{message}");
        assert!(fail_if_gpu_rejected_render(&slot).is_ok(), "the slot is drained by the check");
    }

    #[test]
    fn a_pipeline_is_refused_when_the_cache_moved_to_another_device() {
        let first_device = Arc::new(AtomicBool::new(false));
        let second_device = Arc::new(AtomicBool::new(false));
        assert!(check_same_device_flag(&second_device, Some(&second_device)).is_ok());
        assert!(check_same_device_flag(&second_device, None).is_ok());
        let message = check_same_device_flag(&second_device, Some(&first_device)).unwrap_err().reason;
        assert!(message.contains("has been replaced"), "{message}");
    }

    #[test]
    fn lights_buffer_must_hold_the_emitters_and_the_portals() {
        let three_records = vec![0u8; 3 * LIGHT_RECORD_BYTES];
        assert!(check_lights_hold_portals(&three_records, 2, 1).is_ok());
        assert!(check_lights_hold_portals(&three_records, 3, 0).is_ok());
        let message = check_lights_hold_portals(&three_records, 2, 2).unwrap_err().reason;
        assert!(message.contains("2 light portals after 2 lights"), "{message}");
        assert!(message.contains("holds 3 records and needs 4"), "{message}");
    }

    #[test]
    fn pipeline_key_separates_entry_points_and_sources() {
        assert_eq!(pipeline_key("main", "source a"), pipeline_key("main", "source a"));
        assert_ne!(pipeline_key("main", "source a"), pipeline_key("main", "source b"));
        assert_ne!(pipeline_key("main", "source a"), pipeline_key("other", "source a"));
    }

    #[test]
    fn bounded_cache_never_exceeds_capacity() {
        let mut cache: BoundedCache<u32> = BoundedCache::new(3);
        for index in 0..10u32 {
            cache.insert(pipeline_key("main", &index.to_string()), index);
            assert!(cache.entries.len() <= 3);
        }
        assert_eq!(cache.get(&pipeline_key("main", "9")), Some(9));
    }

    #[test]
    fn bounded_cache_keeps_entries_when_a_known_key_is_replaced() {
        let mut cache: BoundedCache<u32> = BoundedCache::new(2);
        cache.insert(pipeline_key("main", "a"), 1);
        cache.insert(pipeline_key("main", "b"), 2);
        cache.insert(pipeline_key("main", "a"), 3);
        assert_eq!(cache.get(&pipeline_key("main", "a")), Some(3));
        assert_eq!(cache.get(&pipeline_key("main", "b")), Some(2));
    }

    #[test]
    fn poisoned_lock_is_reset_instead_of_failing_later_calls() {
        let cache = Arc::new(Mutex::new(Some(7u32)));
        let panicking = Arc::clone(&cache);
        let outcome = std::thread::spawn(move || {
            let _guard = panicking.lock().unwrap();
            panic!("panic while the cache lock is held");
        })
        .join();
        assert!(outcome.is_err());
        assert!(cache.is_poisoned());
        {
            let guard = lock_resetting_when_poisoned(&cache);
            assert!(guard.is_none());
        }
        assert!(!cache.is_poisoned());
        *lock_resetting_when_poisoned(&cache) = Some(9);
        assert_eq!(*lock_resetting_when_poisoned(&cache), Some(9));
    }

    fn kernel_params_with_flags(kernel_flags: u32) -> Vec<u8> {
        let mut kernel_params = vec![0u8; KERNEL_PARAMS_V2_BYTES];
        kernel_params[0..4].copy_from_slice(&FORMAT_V2_MAGIC.to_le_bytes());
        kernel_params[4..8].copy_from_slice(&FORMAT_V2_VERSION.to_le_bytes());
        kernel_params[KERNEL_PARAMS_KERNEL_FLAGS_BYTE..KERNEL_PARAMS_KERNEL_FLAGS_BYTE + 4]
            .copy_from_slice(&kernel_flags.to_le_bytes());
        kernel_params
    }

    #[test]
    fn a_frame_may_switch_the_light_tree_on_only_when_the_session_holds_the_emitter_tables() {
        let tree_on = kernel_params_with_flags(KERNEL_FLAG_USE_LIGHT_TREE);
        let tree_off = kernel_params_with_flags(0);
        assert!(validate_light_tree_flag_has_tables(&tree_on, 3, true).is_ok());
        assert!(validate_light_tree_flag_has_tables(&tree_on, 0, false).is_ok());
        assert!(validate_light_tree_flag_has_tables(&tree_off, 3, false).is_ok());
        let message = validate_light_tree_flag_has_tables(&tree_on, 3, false)
            .expect_err("the tree flag without emitter tables must be refused")
            .to_string();
        assert!(message.contains("buildNativeInputV2"), "{message}");
    }

    #[test]
    fn a_frame_kernel_params_block_must_be_the_v2_block() {
        assert!(validate_kernel_params_v2(&kernel_params_with_flags(0)).is_ok());
        assert!(validate_kernel_params_v2(&[0u8; 12]).is_err());
        let mut wrong_version = kernel_params_with_flags(0);
        wrong_version[4..8].copy_from_slice(&1u32.to_le_bytes());
        assert!(validate_kernel_params_v2(&wrong_version).is_err());
    }

    #[test]
    fn an_image_of_zero_pixels_or_zero_samples_is_refused() {
        assert!(validate_render_extent(16, 16, 1).is_ok());
        assert!(validate_render_extent(0, 16, 1).is_err());
        assert!(validate_render_extent(16, 0, 1).is_err());
        assert!(validate_render_extent(16, 16, 0).is_err());
    }
}