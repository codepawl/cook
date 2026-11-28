// SPDX-FileCopyrightText: 2011-2022 Blender Foundation
// SPDX-License-Identifier: Apache-2.0
//
// Unidirectional MIS path integrator (`int_*` + `@compute fn main`), ported from Cycles
// `kernel/integrator/{shade_surface.h,shade_light.h,shade_background.h,intersect_closest.h,intersect_shadow.h}`.

// A path takes one loop step per surface hit, transparent pass-through and volume scatter. The step limit is the larger of this
// floor and what the configured bounce limits can use, so `bounces` up to 1024 are never cut short by a fixed step cap.
// Scenes with the default limits (8 bounces, 8 transparent bounces) keep exactly 128 steps.
const INT_MIN_PATH_STEPS: u32 = 128u;
const INT_PATH_STEP_SLACK: u32 = 16u;
// Nested transmissive objects a path can be inside at once. A deeper entry is not tracked: see int_medium_stack_push.
const INT_MEDIUM_STACK_DEPTH: u32 = 4u;

fn int_path_step_limit() -> u32 {
  let configured_steps = kernel_params.max_bounces + kernel_params.max_transparent_bounces + INT_PATH_STEP_SLACK;
  return max(INT_MIN_PATH_STEPS, configured_steps);
}

// Enters a medium. Every transmissive object pushes an entry keyed by its instance id (a clear one with sigma 0), so leaving an
// inner clear object removes its own entry and never the outer absorbing one. When the stack is full the new entry is dropped:
// the path keeps the medium it had, and the later exit finds no matching entry and changes nothing.
fn int_medium_stack_push(
  instances: ptr<function, array<u32, 4>>,
  sigmas: ptr<function, array<vec3<f32>, 4>>,
  depth: ptr<function, u32>,
  instance_index: u32,
  sigma: vec3<f32>,
) {
  if (*depth >= INT_MEDIUM_STACK_DEPTH) {
    return;
  }
  (*instances)[*depth] = instance_index;
  (*sigmas)[*depth] = sigma;
  *depth += 1u;
}

// Leaves a medium: removes the topmost entry of this instance, not blindly the top, because overlapping objects can be left out of order.
fn int_medium_stack_remove(
  instances: ptr<function, array<u32, 4>>,
  sigmas: ptr<function, array<vec3<f32>, 4>>,
  depth: ptr<function, u32>,
  instance_index: u32,
) {
  var found = false;
  var found_slot = 0u;
  for (var slot = *depth; slot > 0u; slot -= 1u) {
    if ((*instances)[slot - 1u] == instance_index) {
      found = true;
      found_slot = slot - 1u;
      break;
    }
  }
  if (!found) {
    return;
  }
  for (var slot = found_slot; slot + 1u < *depth; slot += 1u) {
    (*instances)[slot] = (*instances)[slot + 1u];
    (*sigmas)[slot] = (*sigmas)[slot + 1u];
  }
  *depth -= 1u;
}
const INT_ADAPTIVE_BATCH_SIZE: u32 = 8u;
// The legacy kernel and the CPU tracer use a floor of 0.05 (CONVERGENCE_LUMINANCE_FLOOR); this kernel keeps 1e-3, so the same
// noiseThreshold holds dark pixels to a tighter standard error here.
const INT_ADAPTIVE_LUMINANCE_FLOOR: f32 = 1.0e-3;

struct IntSurfaceHit {
  hit: u32,
  t: f32,
  instance_index: u32,
  triangle_index: u32,
  barycentrics: vec2<f32>,
}

fn int_luminance(rgb: vec3<f32>) -> f32 {
  return 0.2126729 * rgb.x + 0.7151522 * rgb.y + 0.0721750 * rgb.z;
}

// A contribution is kept when it is finite. A scene with dispersion also keeps negative channels: the colour of a single
// wavelength lies outside the sRGB gamut, so its linear sRGB weight has negative lobes that cancel the positive ones only once
// the wavelengths of a pixel are summed (Cycles accumulates them signed too). Clamping each sample at zero instead drops the
// negative lobes and desaturates the fringes while it raises the mean.
fn int_sanitize_radiance(value: vec3<f32>) -> vec3<f32> {
  let valid_x = (value.x >= 0.0 || SCENE_HAS_DISPERSION) && abs(value.x) < 1.0e30;
  let valid_y = (value.y >= 0.0 || SCENE_HAS_DISPERSION) && abs(value.y) < 1.0e30;
  let valid_z = (value.z >= 0.0 || SCENE_HAS_DISPERSION) && abs(value.z) < 1.0e30;
  return vec3<f32>(
    select(0.0, value.x, valid_x),
    select(0.0, value.y, valid_y),
    select(0.0, value.z, valid_z),
  );
}

// Probability that a path with this throughput continues after Russian roulette: the square root of the largest channel, as in
// Cycles `path_state_continuation_probability` (kernel/integrator/path_state.h), which keeps deep paths alive longer than the plain
// throughput and so adds less variance. The floor only guards against a division by a tiny survival probability.
fn int_russian_roulette_survival(throughput: vec3<f32>) -> f32 {
  let largest_channel = max(abs(throughput.x), max(abs(throughput.y), abs(throughput.z)));
  return clamp(sqrt(largest_channel), 0.05, 1.0);
}

fn int_clamp_contribution(raw_value: vec3<f32>, clamp_bounce: i32) -> vec3<f32> {
  var value = int_sanitize_radiance(raw_value);
  let ceiling = select(kernel_params.clamp_direct, kernel_params.clamp_indirect, clamp_bounce > 0);
  if (ceiling > 0.0 && ceiling < 1.0e29) {
    let channel_sum = value.x + value.y + value.z;
    if (channel_sum > ceiling) {
      value *= ceiling / channel_sum;
    }
  }
  return value;
}

fn int_pixel_has_converged(statistics: vec4<f32>) -> bool {
  if ((kernel_params.kernel_flags & KERNEL_FLAG_ADAPTIVE_SAMPLING) == 0u || kernel_params.adaptive_threshold <= 0.0) {
    return false;
  }
  if (statistics.z >= 0.5) {
    return true;
  }
  let min_samples = max(kernel_params.adaptive_min_samples, 16u);
  let taken = u32(statistics.w);
  if (taken < min_samples || (taken - min_samples) % INT_ADAPTIVE_BATCH_SIZE != 0u) {
    return false;
  }
  let count = f32(taken);
  let mean = statistics.x / count;
  let variance = max(0.0, statistics.y / count - mean * mean) * count / max(count - 1.0, 1.0);
  return sqrt(variance / count) < kernel_params.adaptive_threshold * (mean + INT_ADAPTIVE_LUMINANCE_FLOOR);
}

fn int_resolve_instance_index(custom_data: u32, _instance_slot: u32) -> u32 {
  return min(custom_data, max(kernel_params.instance_count, 1u) - 1u);
}

fn int_resolve_triangle_index(instance: InstanceRecord, geometry_index: u32, primitive_index: u32) -> u32 {
  let cutout_offset = select(0u, instance.opaque_triangle_count, geometry_index > 0u);
  return instance.triangle_offset + cutout_offset + primitive_index;
}

fn int_resolve_material_index(instance: InstanceRecord, triangle: TriangleRecord) -> u32 {
  return select(instance.material_override, triangle.material_index, instance.material_override == INVALID_INDEX);
}

struct IntTriangleUvs {
  uv0: vec2<f32>,
  uv1: vec2<f32>,
}

// Both uv sets of a triangle at barycentrics (weight of vertex 1, weight of vertex 2). A triangle without a second set reads
// the first for both.
fn int_interpolate_triangle_uvs(triangle: TriangleRecord, barycentrics: vec2<f32>) -> IntTriangleUvs {
  let u = barycentrics.x;
  let v = barycentrics.y;
  let w = 1.0 - u - v;
  var uvs: IntTriangleUvs;
  uvs.uv0 = w * vec2<f32>(triangle.uv0_u, triangle.uv0_v)
    + u * vec2<f32>(triangle.uv1_u, triangle.uv1_v)
    + v * vec2<f32>(triangle.uv2_u, triangle.uv2_v);
  uvs.uv1 = select(
    uvs.uv0,
    w * triangle.uv_set1_0 + u * triangle.uv_set1_1 + v * triangle.uv_set1_2,
    (triangle.flags & TRIANGLE_FLAG_HAS_UV1) != 0u,
  );
  return uvs;
}

fn int_evaluate_surface_opacity(triangle: TriangleRecord, material: MaterialRecord, barycentrics: vec2<f32>) -> f32 {
  if (material.alpha_mode == ALPHA_MODE_OPAQUE) {
    return 1.0;
  }
  var opacity = clamp(material.alpha, 0.0, 1.0);
  if (material.base_color_tex < 0 && material.alpha_tex < 0) {
    return opacity;
  }
  let uvs = int_interpolate_triangle_uvs(triangle, barycentrics);
  if (material.base_color_tex >= 0) {
    opacity *= texture_sample(material.base_color_tex, uvs.uv0, uvs.uv1).a;
  }
  if (material.alpha_tex >= 0) {
    opacity *= texture_sample(material.alpha_tex, uvs.uv0, uvs.uv1).r;
  }
  return clamp(opacity, 0.0, 1.0);
}

fn int_trace_closest_surface(
  ray_origin: vec3<f32>,
  ray_dir: vec3<f32>,
  initial_t_min: f32,
  t_max: f32,
  visibility_mask: u32,
  self_instance: u32,
  self_triangle: u32,
) -> IntSurfaceHit {
  var result: IntSurfaceHit;
  result.hit = 0u;
  result.t = t_max;
  result.instance_index = INVALID_INDEX;
  result.triangle_index = INVALID_INDEX;
  result.barycentrics = vec2<f32>(0.0, 0.0);

  if (kernel_params.instance_count == 0u || kernel_params.triangle_count == 0u) {
    return result;
  }

  var current_t_min = initial_t_min;
  let step_eps = max(kernel_params.ray_epsilon, 1.0e-6);
  // Declared outside the loop: naga resets a ray_query declared inside one with a null constant each pass, which is
  // invalid SPIR-V. NVIDIA accepts it; Mesa lavapipe loses the device on the first dispatch (#37).
  var query: ray_query;

  for (var pass_step = 0u; pass_step <= int_path_step_limit(); pass_step += 1u) {
    if (current_t_min >= t_max) {
      return result;
    }

    rayQueryInitialize(&query, scene_tlas, RayDesc(0u, visibility_mask & 0xFFu, current_t_min, t_max, ray_origin, ray_dir));
    while (rayQueryProceed(&query)) {
      let candidate = rayQueryGetCandidateIntersection(&query);
      let cand_inst_idx = int_resolve_instance_index(candidate.instance_custom_data, candidate.instance_index);
      let cand_inst = instances[cand_inst_idx];
      if ((cand_inst.visibility_flags & visibility_mask) == 0u) {
        continue;
      }
      let cand_tri_idx = int_resolve_triangle_index(cand_inst, candidate.geometry_index, candidate.primitive_index);
      if (cand_inst_idx == self_instance && cand_tri_idx == self_triangle && candidate.t < initial_t_min + 1.0e-3) {
        continue;
      }
      let cand_tri = triangles[cand_tri_idx];
      let cand_mat = materials[int_resolve_material_index(cand_inst, cand_tri)];
      if (cand_mat.alpha_mode == ALPHA_MODE_MASK) {
        let opacity = int_evaluate_surface_opacity(cand_tri, cand_mat, candidate.barycentrics);
        if (opacity < cand_mat.alpha_cutoff) {
          continue;
        }
      }
      rayQueryConfirmIntersection(&query);
    }

    let committed = rayQueryGetCommittedIntersection(&query);
    if (committed.kind == RAY_QUERY_INTERSECTION_NONE) {
      return result;
    }

    let hit_inst_idx = int_resolve_instance_index(committed.instance_custom_data, committed.instance_index);
    let hit_inst = instances[hit_inst_idx];
    let hit_tri_idx = int_resolve_triangle_index(hit_inst, committed.geometry_index, committed.primitive_index);

    if (hit_inst_idx == self_instance && hit_tri_idx == self_triangle && committed.t < initial_t_min + 1.0e-3) {
      current_t_min = committed.t + step_eps;
      continue;
    }
    if ((hit_inst.visibility_flags & visibility_mask) == 0u) {
      current_t_min = committed.t + step_eps;
      continue;
    }

    let hit_tri = triangles[hit_tri_idx];
    let hit_mat = materials[int_resolve_material_index(hit_inst, hit_tri)];
    if (hit_mat.alpha_mode == ALPHA_MODE_MASK) {
      let opacity = int_evaluate_surface_opacity(hit_tri, hit_mat, committed.barycentrics);
      if (opacity < hit_mat.alpha_cutoff) {
        current_t_min = committed.t + step_eps;
        continue;
      }
    }

    result.hit = 1u;
    result.t = committed.t;
    result.instance_index = hit_inst_idx;
    result.triangle_index = hit_tri_idx;
    result.barycentrics = committed.barycentrics;
    return result;
  }

  return result;
}

fn int_volume_segment_overlap(ray_origin: vec3<f32>, ray_dir: vec3<f32>, min_t: f32, max_t: f32) -> vec2<f32> {
  let inv_dir = vec3<f32>(
    select(1.0 / ray_dir.x, 1.0e30 * select(-1.0, 1.0, ray_dir.x >= 0.0), abs(ray_dir.x) < 1.0e-12),
    select(1.0 / ray_dir.y, 1.0e30 * select(-1.0, 1.0, ray_dir.y >= 0.0), abs(ray_dir.y) < 1.0e-12),
    select(1.0 / ray_dir.z, 1.0e30 * select(-1.0, 1.0, ray_dir.z >= 0.0), abs(ray_dir.z) < 1.0e-12),
  );
  let t0s = (kernel_params.volume_bounds_min - ray_origin) * inv_dir;
  let t1s = (kernel_params.volume_bounds_max - ray_origin) * inv_dir;
  let t_enter = max(min_t, max(min(t0s.x, t1s.x), max(min(t0s.y, t1s.y), min(t0s.z, t1s.z))));
  let t_exit = min(max_t, min(max(t0s.x, t1s.x), min(max(t0s.y, t1s.y), max(t0s.z, t1s.z))));
  return vec2<f32>(t_enter, t_exit);
}

// Cycles turns the smooth transmission of a thin-walled Principled material into a transparent closure for rays that are not
// camera rays, so a shadow ray crosses a smooth thin pane and loses the Fresnel transmittance instead of stopping. Returns the
// factor the ray keeps, or zero when the material is not a smooth thin pane (rough thin glass stays an occluder, as in Cycles).
// Vertex colours and shader graphs are not read here: the tint is the material colour times its base colour texture.
fn int_thin_glass_shadow_transmittance(
  instance: InstanceRecord,
  triangle: TriangleRecord,
  material: MaterialRecord,
  barycentrics: vec2<f32>,
  ray_dir: vec3<f32>,
) -> vec3<f32> {
  if (!SCENE_HAS_GLASS || (material.flags & MATERIAL_FLAG_THIN_WALLED) == 0u) {
    return vec3<f32>(0.0);
  }
  let uvs = int_interpolate_triangle_uvs(triangle, barycentrics);
  var transmission_weight = clamp(material.transmission_weight, 0.0, 1.0);
  if (material.transmission_tex >= 0) {
    transmission_weight = clamp(transmission_weight * texture_sample(material.transmission_tex, uvs.uv0, uvs.uv1).r, 0.0, 1.0);
  }
  var roughness = clamp(material.roughness, 0.0, 1.0);
  var metallic = clamp(material.metallic, 0.0, 1.0);
  if (material.metallic_roughness_tex >= 0) {
    let metallic_roughness = texture_sample(material.metallic_roughness_tex, uvs.uv0, uvs.uv1);
    roughness = clamp(roughness * metallic_roughness.g, 0.0, 1.0);
    metallic = clamp(metallic * metallic_roughness.b, 0.0, 1.0);
  }
  let transmission_layer_weight = transmission_weight * (1.0 - metallic);
  if (transmission_layer_weight <= CLOSURE_WEIGHT_CUTOFF) {
    return vec3<f32>(0.0);
  }
  let base_alpha = roughness * roughness;
  let transmission_alpha = closure_thin_glass_transmission_alpha(base_alpha, max(material.ior, 1e-5));
  if (!bsdf_mf_is_singular(transmission_alpha, transmission_alpha)) {
    return vec3<f32>(0.0);
  }

  var base_color = max(material.base_color, vec3<f32>(0.0));
  if (material.base_color_tex >= 0) {
    base_color = max(base_color * texture_sample(material.base_color_tex, uvs.uv0, uvs.uv1).rgb, vec3<f32>(0.0));
  }
  var specular_tint = max(material.f82_tint, vec3<f32>(0.0));
  if ((material.flags & MATERIAL_FLAG_F82_METALLIC) == 0u && all(specular_tint == vec3<f32>(0.0))) {
    specular_tint = vec3<f32>(1.0);
  }
  let thin_film_thickness = select(0.0, material.thin_film_thickness, SCENE_HAS_THIN_FILM);
  let thin_film_ior = select(0.0, max(material.thin_film_ior, 1e-5), thin_film_thickness > BSDF_MF_THINFILM_CUTOFF);

  let raw_normal = cross(int_transform_vector(instance, triangle.edge1), int_transform_vector(instance, triangle.edge2));
  let normal_length = length(raw_normal);
  var cos_incidence = 1.0;
  if (normal_length > 1.0e-16) {
    cos_incidence = abs(dot(ray_dir, raw_normal / normal_length));
  }
  let fresnel = closure_thin_glass_fresnel(
    specular_tint,
    clamp(base_color, vec3<f32>(0.0), vec3<f32>(1.0)),
    max(material.ior, 1e-5),
    thin_film_thickness,
    thin_film_ior,
    cos_incidence,
  );
  return fresnel.transmittance * transmission_layer_weight;
}

fn int_instance_passes_lamp_light(inst_idx: u32, lamp_pass_lo: u32, lamp_pass_hi: u32) -> bool {
  if (!SCENE_HAS_LAMP_SHADOW_PASS || (lamp_pass_lo == 0u && lamp_pass_hi == 0u)) {
    return false;
  }
  let ext_idx = kernel_params.instance_count + inst_idx;
  if (ext_idx >= arrayLength(&instances)) {
    return false;
  }
  let lamp_ext = instances[ext_idx];
  return ((lamp_ext.light_group_mask_lo & lamp_pass_lo) | (lamp_ext.light_group_mask_hi & lamp_pass_hi)) != 0u;
}

fn int_trace_shadow(
  ray_origin: vec3<f32>,
  ray_dir: vec3<f32>,
  max_distance: f32,
  self_instance: u32,
  self_triangle: u32,
  target_instance: u32,
  target_triangle: u32,
  path_transparent_bounces: u32,
  lamp_pass_lo: u32,
  lamp_pass_hi: u32,
) -> vec3<f32> {
  let step_eps = max(kernel_params.ray_epsilon, 1.0e-6);
  let shadow_t_max = select(1.0e30, max(max_distance - step_eps, 0.0), max_distance < 1.0e29);
  var transmittance = vec3<f32>(1.0);
  // At function scope for the same reason as in the closest-hit trace above (#37).
  var query: ray_query;

  if (shadow_t_max > 0.0 && kernel_params.instance_count > 0u && kernel_params.triangle_count > 0u) {
    var current_t_min = 0.0;
    // `integrate_shadow_max_transparent_hits` (kernel/integrator/intersect_shadow.h) allows
    // max(transparent_max_bounce - transparent_bounce, 0) transparent hits: the transparent
    // surfaces the camera path already passed count against the same limit as the shadow ray's.
    var transparent_hits = path_transparent_bounces;
    for (var step = 0u; step <= int_path_step_limit(); step += 1u) {
      if (current_t_min >= shadow_t_max) {
        break;
      }
      rayQueryInitialize(
        &query,
        scene_tlas,
        RayDesc(0u, INSTANCE_VISIBILITY_SHADOW, current_t_min, shadow_t_max, ray_origin, ray_dir),
      );
      while (rayQueryProceed(&query)) {
        let candidate = rayQueryGetCandidateIntersection(&query);
        let cand_inst_idx = int_resolve_instance_index(candidate.instance_custom_data, candidate.instance_index);
        let cand_inst = instances[cand_inst_idx];
        if ((cand_inst.visibility_flags & INSTANCE_VISIBILITY_SHADOW) == 0u
          || int_instance_passes_lamp_light(cand_inst_idx, lamp_pass_lo, lamp_pass_hi)) {
          continue;
        }
        let cand_tri_idx = int_resolve_triangle_index(cand_inst, candidate.geometry_index, candidate.primitive_index);
        if (cand_inst_idx == self_instance && cand_tri_idx == self_triangle && candidate.t < 1.0e-3) {
          continue;
        }
        if (cand_inst_idx == target_instance && cand_tri_idx == target_triangle) {
          continue;
        }
        let cand_tri = triangles[cand_tri_idx];
        let cand_mat = materials[int_resolve_material_index(cand_inst, cand_tri)];
        if (cand_mat.alpha_mode == ALPHA_MODE_MASK) {
          let opacity = int_evaluate_surface_opacity(cand_tri, cand_mat, candidate.barycentrics);
          if (opacity < cand_mat.alpha_cutoff) {
            continue;
          }
        }
        rayQueryConfirmIntersection(&query);
      }

      let committed = rayQueryGetCommittedIntersection(&query);
      if (committed.kind == RAY_QUERY_INTERSECTION_NONE) {
        break;
      }
      let hit_inst_idx = int_resolve_instance_index(committed.instance_custom_data, committed.instance_index);
      let hit_inst = instances[hit_inst_idx];
      let hit_tri_idx = int_resolve_triangle_index(hit_inst, committed.geometry_index, committed.primitive_index);

      if ((hit_inst_idx == self_instance && hit_tri_idx == self_triangle && committed.t < 1.0e-3)
        || (hit_inst_idx == target_instance && hit_tri_idx == target_triangle)
        || (hit_inst.visibility_flags & INSTANCE_VISIBILITY_SHADOW) == 0u
        || int_instance_passes_lamp_light(hit_inst_idx, lamp_pass_lo, lamp_pass_hi)) {
        current_t_min = committed.t + step_eps;
        continue;
      }

      let hit_tri = triangles[hit_tri_idx];
      let hit_mat = materials[int_resolve_material_index(hit_inst, hit_tri)];
      // A cutout that passed its alpha test above is solid: its alpha reads 1 from there on, as it does for a ray that hits it
      // and as Cycles sees the 0 or 1 of a cutoff node. Taking the stored alpha as partial transparency again lets light through
      // every texel of a map whose alpha is below 1, a quarter of it at an alpha of 0.75 (#1030).
      let supports_transparent_shadow = hit_mat.alpha_mode != ALPHA_MODE_MASK
        && (hit_mat.alpha_mode == ALPHA_MODE_BLEND || (hit_mat.flags & MATERIAL_FLAG_TRANSPARENT_SHADOW) != 0u);
      if (supports_transparent_shadow) {
        let opacity = int_evaluate_surface_opacity(hit_tri, hit_mat, committed.barycentrics);
        if (opacity < 1.0) {
          if (transparent_hits >= kernel_params.max_transparent_bounces) {
            return vec3<f32>(0.0);
          }
          transmittance *= (1.0 - opacity);
          transparent_hits += 1u;
          current_t_min = committed.t + step_eps;
          continue;
        }
      }
      let thin_glass_transmittance = int_thin_glass_shadow_transmittance(hit_inst, hit_tri, hit_mat, committed.barycentrics, ray_dir);
      if (any(thin_glass_transmittance > vec3<f32>(0.0))) {
        if (transparent_hits >= kernel_params.max_transparent_bounces) {
          return vec3<f32>(0.0);
        }
        transmittance *= thin_glass_transmittance;
        transparent_hits += 1u;
        current_t_min = committed.t + step_eps;
        continue;
      }
      return vec3<f32>(0.0);
    }
  }

  if (SCENE_HAS_VOLUME && (kernel_params.kernel_flags & KERNEL_FLAG_HAS_VOLUME) != 0u && kernel_params.volume_density > 0.0) {
    let overlap = int_volume_segment_overlap(ray_origin, ray_dir, 0.0, shadow_t_max);
    if (overlap.y > overlap.x) {
      transmittance *= exp(-kernel_params.volume_density * (overlap.y - overlap.x));
    }
  }

  if (SCENE_HAS_GRID_VOLUME && kernel_params.grid_volume_count > 0u) {
    transmittance *= vg_shadow_transmittance(ray_origin, ray_dir, shadow_t_max);
  }

  return transmittance;
}

fn int_transform_point(instance: InstanceRecord, point_obj: vec3<f32>) -> vec3<f32> {
  return vec3<f32>(
    dot(instance.object_to_world_row0.xyz, point_obj) + instance.object_to_world_row0.w,
    dot(instance.object_to_world_row1.xyz, point_obj) + instance.object_to_world_row1.w,
    dot(instance.object_to_world_row2.xyz, point_obj) + instance.object_to_world_row2.w,
  );
}

fn int_transform_vector(instance: InstanceRecord, vec_obj: vec3<f32>) -> vec3<f32> {
  return vec3<f32>(
    dot(instance.object_to_world_row0.xyz, vec_obj),
    dot(instance.object_to_world_row1.xyz, vec_obj),
    dot(instance.object_to_world_row2.xyz, vec_obj),
  );
}

fn int_transform_normal_unnormalized(instance: InstanceRecord, normal_obj: vec3<f32>) -> vec3<f32> {
  return normal_obj.x * instance.world_to_object_row0.xyz
    + normal_obj.y * instance.world_to_object_row1.xyz
    + normal_obj.z * instance.world_to_object_row2.xyz;
}

fn int_transform_normal(instance: InstanceRecord, normal_obj: vec3<f32>, fallback: vec3<f32>) -> vec3<f32> {
  let world_normal = int_transform_normal_unnormalized(instance, normal_obj);
  let len = length(world_normal);
  if (len > 1.0e-12) {
    return world_normal / len;
  }
  return fallback;
}

// Ray cone of a camera ray: x is the width of the cone at the ray origin (a pixel for an orthographic camera, 0 for a pinhole),
// y its spread, the angle one pixel covers (twice the length of `camera_up`, the half height of the image plane at unit
// distance, over the image height). The aperture and the pixel filter are left out.
fn int_camera_ray_cone() -> vec2<f32> {
  let pixel_size = 2.0 * length(kernel_params.camera_up) / f32(max(kernel_params.image_height, 1u));
  if ((kernel_params.kernel_flags & KERNEL_FLAG_ORTHOGRAPHIC_CAMERA) != 0u) {
    return vec2<f32>(pixel_size, 0.0);
  }
  return vec2<f32>(0.0, pixel_size);
}

// How much a bounce widens the cone. A diffuse or sheen lobe scatters over a hemisphere, so it widens by one radian; a glossy,
// coat or glass lobe by twice its roughness alpha (at most one radian); a mirror or a straight-through lobe not at all.
// The curvature of the surface is not counted.
fn int_bounce_cone_spread(closure: ptr<function, Closure>, sampled_lobe_type: u32) -> f32 {
  if (sampled_lobe_type == LOBE_DIFFUSE || sampled_lobe_type == LOBE_SHEEN || sampled_lobe_type == LOBE_DIFFUSE_TRANSMISSION) {
    return 1.0;
  }
  var widest_alpha = 0.0;
  for (var lobe_index = 0u; lobe_index < (*closure).lobe_count; lobe_index += 1u) {
    let lobe = (*closure).lobes[lobe_index];
    if (lobe.lobe_type == sampled_lobe_type) {
      widest_alpha = max(widest_alpha, max(lobe.alpha_x, lobe.alpha_y));
    }
  }
  return min(2.0 * widest_alpha, 1.0);
}

// The width of the ray footprint on the surface in `uv0` units: the cone width at the hit, times the uv units per world unit
// of the triangle (sqrt of its uv area over its surface area). On the surface the footprint is an ellipse whose long axis is
// the cone width over cos, the cosine being that of the angle between the ray and the geometric normal. One mip level
// is chosen for both axes, from the geometric mean of the two: width over sqrt(cos), cos at least 0.1. The long axis would
// blur across the short one, the short axis would leave the long one aliased. `uv1` is read with the density of `uv0`.
// The samples of a pixel already average over its footprint, so the width is scaled by max(1/8, 1/sqrt(samples per pixel))
// as pbrt scales its ray differentials; a level as wide as the whole footprint would blur twice.
fn int_uv_footprint(
  ray_cone: vec2<f32>,
  hit_distance: f32,
  wo: vec3<f32>,
  geometric_normal: vec3<f32>,
  twice_surface_area: f32,
  twice_uv_area: f32,
) -> f32 {
  if (twice_surface_area <= 1.0e-20) {
    return 0.0;
  }
  let cone_width = ray_cone.x + ray_cone.y * hit_distance;
  let facing = max(abs(dot(wo, geometric_normal)), 0.1);
  let uv_per_world_unit = sqrt(twice_uv_area / twice_surface_area);
  let samples_per_pixel_scale = clamp(inverseSqrt(f32(max(kernel_params.total_samples, 1u))), 0.125, 1.0);
  return cone_width / sqrt(facing) * uv_per_world_unit * samples_per_pixel_scale;
}

fn int_build_shading_point(surface_hit: IntSurfaceHit, wo: vec3<f32>, ray_cone: vec2<f32>) -> ShadingPoint {
  let instance = instances[surface_hit.instance_index];
  let triangle = triangles[surface_hit.triangle_index];
  let bary_u = surface_hit.barycentrics.x;
  let bary_v = surface_hit.barycentrics.y;
  let bary_w = 1.0 - bary_u - bary_v;

  let pos_obj = triangle.p0 + triangle.edge1 * bary_u + triangle.edge2 * bary_v;
  let pos_world = int_transform_point(instance, pos_obj);
  let world_edge1 = int_transform_vector(instance, triangle.edge1);
  let world_edge2 = int_transform_vector(instance, triangle.edge2);
  var raw_ng = cross(world_edge1, world_edge2);
  if ((instance.visibility_flags & INSTANCE_FLAG_NEGATIVE_SCALE) != 0u) {
    raw_ng = -raw_ng;
  }
  let ng_len = length(raw_ng);
  let outward_ng = select(wo, raw_ng / ng_len, ng_len > 1.0e-16);
  let is_front = dot(outward_ng, wo) >= 0.0;
  let geometric_normal = select(-outward_ng, outward_ng, is_front);

  var shading_normal = geometric_normal;
  if ((triangle.flags & TRIANGLE_FLAG_SMOOTH_NORMALS) != 0u) {
    let interp_n = bary_w * triangle.n0 + bary_u * triangle.n1 + bary_v * triangle.n2;
    let outward_ns = int_transform_normal(instance, interp_n, outward_ng);
    let oriented_ns = select(-outward_ns, outward_ns, is_front);
    if (dot(oriented_ns, geometric_normal) > 0.0) {
      shading_normal = oriented_ns;
    }
  }

  let uv0_0 = vec2<f32>(triangle.uv0_u, triangle.uv0_v);
  let uv0_1 = vec2<f32>(triangle.uv1_u, triangle.uv1_v);
  let uv0_2 = vec2<f32>(triangle.uv2_u, triangle.uv2_v);
  let uv0 = bary_w * uv0_0 + bary_u * uv0_1 + bary_v * uv0_2;
  let uv1 = select(
    uv0,
    bary_w * triangle.uv_set1_0 + bary_u * triangle.uv_set1_1 + bary_v * triangle.uv_set1_2,
    (triangle.flags & TRIANGLE_FLAG_HAS_UV1) != 0u,
  );
  let vertex_color = select(
    vec3<f32>(1.0),
    bary_w * triangle.color0 + bary_u * triangle.color1 + bary_v * triangle.color2,
    (triangle.flags & TRIANGLE_FLAG_HAS_VERTEX_COLORS) != 0u,
  );

  var tangent = vec3<f32>(0.0);
  var bitangent = vec3<f32>(0.0);
  var built_frame = false;
  if ((triangle.flags & TRIANGLE_FLAG_HAS_TANGENTS) != 0u) {
    let interp_t = bary_w * triangle.tangent0 + bary_u * triangle.tangent1 + bary_v * triangle.tangent2;
    var world_t = int_transform_vector(instance, interp_t);
    world_t -= shading_normal * dot(world_t, shading_normal);
    let t_len = length(world_t);
    if (t_len > 1.0e-8) {
      tangent = world_t / t_len;
      let scale_sign = select(1.0, -1.0, (instance.visibility_flags & INSTANCE_FLAG_NEGATIVE_SCALE) != 0u);
      let hand_sign = select(1.0, -1.0, triangle.tangent_sign < 0.0) * scale_sign;
      bitangent = cross(shading_normal, tangent) * hand_sign;
      built_frame = true;
    }
  }
  if (!built_frame) {
    let duv1 = uv0_1 - uv0_0;
    let duv2 = uv0_2 - uv0_0;
    let det = duv1.x * duv2.y - duv2.x * duv1.y;
    if (abs(det) > 1.0e-12) {
      var grad_t = (world_edge1 * duv2.y - world_edge2 * duv1.y) / det;
      let grad_b = (world_edge2 * duv1.x - world_edge1 * duv2.x) / det;
      grad_t -= shading_normal * dot(grad_t, shading_normal);
      let t_len = length(grad_t);
      if (t_len > 1.0e-8) {
        tangent = grad_t / t_len;
        let raw_b = cross(shading_normal, tangent);
        let hand = select(1.0, -1.0, dot(raw_b, grad_b) < 0.0);
        bitangent = raw_b * hand;
        built_frame = true;
      }
    }
  }
  if (!built_frame) {
    lgt_make_orthonormal_basis(shading_normal, &tangent, &bitangent);
  }

  // Cycles' Normal Map node builds the tilted normal in object space and moves it to world space as a normal, so on a
  // non-uniformly scaled instance the tilt shrinks along the stretched axes. Moving the object-space tangent and bitangent as
  // normals gives the same result when the map is read as `tangent * x + bitangent * y + normal * z` (#1111).
  var normal_map_tangent = vec3<f32>(0.0);
  var normal_map_bitangent = vec3<f32>(0.0);
  if ((triangle.flags & TRIANGLE_FLAG_HAS_TANGENTS) != 0u && (triangle.flags & TRIANGLE_FLAG_SMOOTH_NORMALS) != 0u) {
    let object_tangent = bary_w * triangle.tangent0 + bary_u * triangle.tangent1 + bary_v * triangle.tangent2;
    let object_normal = bary_w * triangle.n0 + bary_u * triangle.n1 + bary_v * triangle.n2;
    let object_bitangent = cross(object_normal, object_tangent) * select(1.0, -1.0, triangle.tangent_sign < 0.0);
    let moved_normal_length = length(int_transform_normal_unnormalized(instance, object_normal));
    if (moved_normal_length > 1.0e-12) {
      let orientation = select(-1.0, 1.0, is_front) / moved_normal_length;
      normal_map_tangent = int_transform_normal_unnormalized(instance, object_tangent) * orientation;
      normal_map_bitangent = int_transform_normal_unnormalized(instance, object_bitangent) * orientation;
    }
  }

  var emissive_index = INVALID_INDEX;
  if (instance.emissive_base_offset != INVALID_INDEX && triangle.local_emissive_offset != INVALID_INDEX) {
    emissive_index = instance.emissive_base_offset + triangle.local_emissive_offset;
  }

  var point: ShadingPoint;
  point.normal_map_tangent = normal_map_tangent;
  point.normal_map_bitangent = normal_map_bitangent;
  point.position = pos_world;
  point.ray_t = surface_hit.t;
  point.geometric_normal = geometric_normal;
  point.front_face = select(0u, 1u, is_front);
  point.shading_normal = shading_normal;
  point.material_index = int_resolve_material_index(instance, triangle);
  point.coat_normal = shading_normal;
  point.instance_index = surface_hit.instance_index;
  point.tangent = tangent;
  point.triangle_index = surface_hit.triangle_index;
  point.bitangent = bitangent;
  point.emissive_index = emissive_index;
  point.uv0 = uv0;
  point.uv1 = uv1;
  point.barycentrics = surface_hit.barycentrics;
  point.object_random = instance.object_random;
  point.light_group_mask_lo = instance.light_group_mask_lo;
  point.vertex_color = vertex_color;
  point.light_group_mask_hi = instance.light_group_mask_hi;
  point.uv_footprint = 0.0;
  if (SCENE_HAS_TEXTURE_MIPS && (kernel_params.kernel_flags & KERNEL_FLAG_TEXTURE_MIPS) != 0u) {
    let uv_edge1 = uv0_1 - uv0_0;
    let uv_edge2 = uv0_2 - uv0_0;
    let twice_uv_area = abs(uv_edge1.x * uv_edge2.y - uv_edge2.x * uv_edge1.y);
    point.uv_footprint = int_uv_footprint(ray_cone, surface_hit.t, wo, geometric_normal, ng_len, twice_uv_area);
  }
  return point;
}

fn int_ray_offset_origin(point: ptr<function, ShadingPoint>, wi: vec3<f32>) -> vec3<f32> {
  let sign_ng = select(-1.0, 1.0, dot((*point).geometric_normal, wi) >= 0.0);
  let scale = max(kernel_params.ray_epsilon, 1.0e-5 * max(1.0, max(abs((*point).position.x), max(abs((*point).position.y), abs((*point).position.z)))));
  return (*point).position + (*point).geometric_normal * (sign_ng * scale);
}

fn int_apply_filter_glossy(closure: ptr<function, Closure>, inv_filter_glossy: f32, min_ray_pdf: f32) {
  if (inv_filter_glossy >= 1.0e29) {
    return;
  }
  let blur_pdf = inv_filter_glossy * min_ray_pdf;
  if (blur_pdf >= 1.0) {
    return;
  }
  let blur_roughness = sqrt(max(0.0, 1.0 - blur_pdf)) * 0.5;
  let count = min((*closure).lobe_count, MAX_CLOSURE_LOBES);
  for (var i = 0u; i < count; i += 1u) {
    let lobe_type = (*closure).lobes[i].lobe_type;
    if (lobe_type == LOBE_GLOSSY_GGX || lobe_type == LOBE_GLASS_GGX || lobe_type == LOBE_COAT_GGX) {
      // With caustic light tracing a smooth glass or mirror lobe stays smooth: the light paths follow it exactly, and the camera
      // paths must see it as singular too, or they would keep a blurred copy of the caustic the light paths already carry.
      if (FRAME_HAS_CAUSTIC_LIGHT_TRACING && kernel_params.caustic_photons > 0u
        && bsdf_mf_is_singular((*closure).lobes[i].alpha_x, (*closure).lobes[i].alpha_y)) {
        continue;
      }
      (*closure).lobes[i].alpha_x = max(blur_roughness, (*closure).lobes[i].alpha_x);
      (*closure).lobes[i].alpha_y = max(blur_roughness, (*closure).lobes[i].alpha_y);
    }
  }
}

fn int_is_singular_bsdf_sample(closure: ptr<function, Closure>, point: ptr<function, ShadingPoint>, sample: ClosureSample) -> bool {
  if (
    sample.sampled_lobe_type == LOBE_DIFFUSE
    || sample.sampled_lobe_type == LOBE_SHEEN
    || sample.sampled_lobe_type == LOBE_DIFFUSE_TRANSMISSION
  ) {
    return false;
  }
  let wi_below = dot((*point).geometric_normal, sample.wi) < 0.0;
  let count = min((*closure).lobe_count, MAX_CLOSURE_LOBES);
  for (var i = 0u; i < count; i += 1u) {
    let lobe = (*closure).lobes[i];
    if (lobe.lobe_type != sample.sampled_lobe_type) {
      continue;
    }
    if (lobe.lobe_type == LOBE_GLOSSY_GGX) {
      let is_tw_trans = (lobe.flags & LOBE_FLAG_THIN_WALLED) != 0u;
      if (is_tw_trans != wi_below) {
        continue;
      }
    }
    if (bsdf_mf_is_singular(lobe.alpha_x, lobe.alpha_y)) {
      return true;
    }
    if (lobe.lobe_type == LOBE_GLASS_GGX && wi_below && abs(lobe.ior - 1.0) < 1.0e-4) {
      return true;
    }
  }
  return false;
}

fn int_closure_has_transmission(closure: ptr<function, Closure>) -> bool {
  for (var lobe_index = 0u; lobe_index < (*closure).lobe_count; lobe_index += 1u) {
    let lobe_type = (*closure).lobes[lobe_index].lobe_type;
    if (lobe_type == LOBE_GLASS_GGX || lobe_type == LOBE_DIFFUSE_TRANSMISSION) {
      return true;
    }
  }
  return false;
}

// True when closure_eval can return a non-zero value for some direction: it skips lobes without sample weight and transparent lobes,
// and the glossy, glass and coat evals return zero for a singular alpha. Diffuse, sheen and translucent lobes are always evaluable.
// When this is false every direct light sample would be rejected after its light and shadow work, so the loop is skipped.
fn int_closure_has_evaluable_lobe(closure: ptr<function, Closure>) -> bool {
  for (var lobe_index = 0u; lobe_index < (*closure).lobe_count; lobe_index += 1u) {
    let lobe = (*closure).lobes[lobe_index];
    if (lobe.sample_weight <= 0.0) {
      continue;
    }
    let is_microfacet_lobe = lobe.lobe_type == LOBE_GLOSSY_GGX || lobe.lobe_type == LOBE_GLASS_GGX || lobe.lobe_type == LOBE_COAT_GGX;
    if (is_microfacet_lobe) {
      if (!bsdf_mf_is_singular(lobe.alpha_x, lobe.alpha_y)) {
        return true;
      }
      continue;
    }
    if (lobe.lobe_type == LOBE_DIFFUSE || lobe.lobe_type == LOBE_SHEEN || lobe.lobe_type == LOBE_DIFFUSE_TRANSMISSION) {
      return true;
    }
  }
  return false;
}

// The light a direct sample would carry to the vertex if nothing blocked it, with the MIS weight, the BSDF and the medium applied.
// Zero when the sample is invalid or the BSDF gives it nothing.
fn int_direct_sample_unshadowed(
  sample: LgtDirectSample,
  closure: ptr<function, Closure>,
  wo: vec3<f32>,
  throughput: vec3<f32>,
  medium_sigma: vec3<f32>,
  in_medium: bool,
) -> vec3<f32> {
  if (sample.valid == 0u || sample.pdf <= 0.0) {
    return vec3<f32>(0.0);
  }
  let bsdf = closure_eval(closure, sample.wi, wo);
  if (bsdf.value.x <= 0.0 && bsdf.value.y <= 0.0 && bsdf.value.z <= 0.0) {
    return vec3<f32>(0.0);
  }
  let nee_only = (kernel_params.kernel_flags & KERNEL_FLAG_TEST_NEE_ONLY) != 0u;
  let mis_weight = select(lgt_power_heuristic(sample.pdf, bsdf.pdf), 1.0, sample.is_delta != 0u || nee_only);
  if (mis_weight <= 0.0) {
    return vec3<f32>(0.0);
  }
  var unshadowed = throughput * bsdf.value * sample.radiance * (mis_weight / sample.pdf);
  if (in_medium && sample.distance < 1.0e29) {
    unshadowed *= exp(-medium_sigma * sample.distance);
  }
  return unshadowed;
}

fn int_direct_sample_visibility(
  sample: LgtDirectSample,
  point: ptr<function, ShadingPoint>,
  transparent_bounces: u32,
) -> vec3<f32> {
  if (sample.cast_shadow == 0u) {
    return vec3<f32>(1.0);
  }
  let shadow_origin = int_ray_offset_origin(point, sample.wi);
  return int_trace_shadow(
    shadow_origin,
    sample.wi,
    sample.distance,
    (*point).instance_index,
    (*point).triangle_index,
    sample.target_instance,
    sample.target_triangle,
    transparent_bounces,
    sample.lamp_pass_lo,
    sample.lamp_pass_hi,
  );
}

fn int_accumulate_direct_sample(
  sample: LgtDirectSample,
  closure: ptr<function, Closure>,
  point: ptr<function, ShadingPoint>,
  wo: vec3<f32>,
  throughput: vec3<f32>,
  medium_sigma: vec3<f32>,
  in_medium: bool,
  bounce: u32,
  transparent_bounces: u32,
  radiance: ptr<function, vec3<f32>>,
) {
  let unshadowed = int_direct_sample_unshadowed(sample, closure, wo, throughput, medium_sigma, in_medium);
  if (unshadowed.x <= 0.0 && unshadowed.y <= 0.0 && unshadowed.z <= 0.0) {
    return;
  }
  let visibility = int_direct_sample_visibility(sample, point, transparent_bounces);
  if (visibility.x <= 0.0 && visibility.y <= 0.0 && visibility.z <= 0.0) {
    return;
  }
  *radiance += int_clamp_contribution(unshadowed * visibility, i32(bounce));
}

// KERNEL_FLAG_SHADOW_RAY_PICK: of the direct samples of one vertex, traces a shadow ray for one, picked in proportion to the
// luminance of its unshadowed contribution, and divides by the probability of the pick. A sample with no contribution is never
// picked and adds nothing either way, so the estimate has the same mean as tracing every sample. The clamp acts on the rescaled
// value, as it acts on the final value of each sample when every sample is traced.
fn int_accumulate_picked_direct_sample(
  samples: ptr<function, array<LgtDirectSample, 3>>,
  unshadowed_values: ptr<function, array<vec3<f32>, 3>>,
  point: ptr<function, ShadingPoint>,
  pick_random: f32,
  bounce: u32,
  transparent_bounces: u32,
  radiance: ptr<function, vec3<f32>>,
) {
  var pick_weights = vec3<f32>(0.0);
  for (var candidate_index = 0u; candidate_index < 3u; candidate_index += 1u) {
    pick_weights[candidate_index] = max(int_luminance((*unshadowed_values)[candidate_index]), 0.0);
  }
  let total_weight = pick_weights.x + pick_weights.y + pick_weights.z;
  if (!(total_weight > 0.0)) {
    return;
  }
  let pick_target = clamp(pick_random, 0.0, 0.99999994) * total_weight;
  var picked_index = 0u;
  var weight_before = 0.0;
  for (var candidate_index = 0u; candidate_index < 3u; candidate_index += 1u) {
    let candidate_weight = pick_weights[candidate_index];
    if (candidate_weight <= 0.0) {
      continue;
    }
    picked_index = candidate_index;
    if (pick_target < weight_before + candidate_weight) {
      break;
    }
    weight_before += candidate_weight;
  }
  let pick_probability = pick_weights[picked_index] / total_weight;
  let picked_sample = (*samples)[picked_index];
  let visibility = int_direct_sample_visibility(picked_sample, point, transparent_bounces);
  if (visibility.x <= 0.0 && visibility.y <= 0.0 && visibility.z <= 0.0) {
    return;
  }
  let rescaled = (*unshadowed_values)[picked_index] / pick_probability;
  *radiance += int_clamp_contribution(rescaled * visibility, i32(bounce));
}

fn int_eval_henyey_greenstein(cos_theta: f32, g: f32) -> f32 {
  let g_clamped = clamp(g, -0.99, 0.99);
  let g2 = g_clamped * g_clamped;
  let denom = max(1.0 + g2 - 2.0 * g_clamped * cos_theta, 1.0e-8);
  return (0.25 * INV_PI) * (1.0 - g2) / (denom * sqrt(denom));
}

fn int_sample_henyey_greenstein(incident_dir: vec3<f32>, g: f32, rand_uv: vec2<f32>, pdf_out: ptr<function, f32>) -> vec3<f32> {
  let g_clamped = clamp(g, -0.99, 0.99);
  var cos_theta = 1.0 - 2.0 * rand_uv.x;
  if (abs(g_clamped) > 1.0e-4) {
    let g2 = g_clamped * g_clamped;
    let term = (1.0 - g2) / (1.0 - g_clamped + 2.0 * g_clamped * rand_uv.x);
    cos_theta = clamp((1.0 + g2 - term * term) / (2.0 * g_clamped), -1.0, 1.0);
  }
  let sin_theta = sqrt(max(0.0, 1.0 - cos_theta * cos_theta));
  let phi = TWO_PI * rand_uv.y;
  var axis_x: vec3<f32>;
  var axis_y: vec3<f32>;
  lgt_make_orthonormal_basis(incident_dir, &axis_x, &axis_y);
  *pdf_out = int_eval_henyey_greenstein(cos_theta, g_clamped);
  return normalize(axis_x * (sin_theta * cos(phi)) + axis_y * (sin_theta * sin(phi)) + incident_dir * cos_theta);
}

fn int_accumulate_volume_direct_sample(
  sample: LgtDirectSample,
  scatter_pos: vec3<f32>,
  incident_dir: vec3<f32>,
  throughput: vec3<f32>,
  medium_sigma: vec3<f32>,
  in_medium: bool,
  anisotropy: f32,
  bounce: u32,
  transparent_bounces: u32,
  radiance: ptr<function, vec3<f32>>,
) {
  if (sample.valid == 0u || sample.pdf <= 0.0) {
    return;
  }
  let phase = int_eval_henyey_greenstein(dot(incident_dir, sample.wi), anisotropy);
  let mis_weight = select(lgt_power_heuristic(sample.pdf, phase), 1.0, sample.is_delta != 0u);
  var unshadowed = throughput * sample.radiance * (phase * mis_weight / sample.pdf);
  // The light sample travels through the medium the scatter point sits in, as in the surface estimator.
  if (in_medium && sample.distance < 1.0e29) {
    unshadowed *= exp(-medium_sigma * sample.distance);
  }
  if (unshadowed.x <= 0.0 && unshadowed.y <= 0.0 && unshadowed.z <= 0.0) {
    return;
  }
  var visibility = vec3<f32>(1.0);
  if (sample.cast_shadow != 0u) {
    visibility = int_trace_shadow(
      scatter_pos,
      sample.wi,
      sample.distance,
      INVALID_INDEX,
      INVALID_INDEX,
      sample.target_instance,
      sample.target_triangle,
      transparent_bounces,
      sample.lamp_pass_lo,
      sample.lamp_pass_hi,
    );
  }
  *radiance += int_clamp_contribution(unshadowed * visibility, i32(bounce));
}

// ---- Caustic light tracing (KERNEL_FLAG_CAUSTIC_LIGHT_TRACING) -------------------------------------------------------------------
// A light path starts on an emissive triangle (chosen by the emissive CDF, a point uniform in area, a cosine direction on a random
// side), follows only smooth glass and mirror bounces (the samples `int_is_singular_bsdf_sample` calls singular) and at every vertex
// with a non-singular lobe joins the pinhole camera, if the path crossed at least one non-thin-walled caster. The contribution is
// splatted into `caustic_splat`. A path that meets a rough or diffuse lobe by sampling ends there. The camera paths in `main` drop
// the light that these paths carry (a diffuse vertex, then a smooth caster, then an emitter), so no light counts twice. There is no
// MIS between the two: the camera path's chance to find a small emitter through glass is what light tracing replaces.

const LT_FIXED_POINT_SCALE: f32 = 4096.0;
// One photon adds at most this much to a channel of a pixel, before the fixed point scale; a firefly past it is cut, not wrapped.
const LT_MAX_CHANNEL_CONTRIBUTION: f32 = 65536.0;
const LT_MAX_VERTICES: u32 = 24u;

fn lt_draw(photon_key: vec3<u32>, draw_counter: ptr<function, u32>) -> vec4<f32> {
  let words = smp_pcg4d(vec4<u32>(photon_key.x, photon_key.y, photon_key.z, *draw_counter + 0x1B873593u));
  *draw_counter += 1u;
  return vec4<f32>(
    smp_word_to_unit_float(words.x),
    smp_word_to_unit_float(words.y),
    smp_word_to_unit_float(words.z),
    smp_word_to_unit_float(words.w),
  );
}

struct LtCameraConnection {
  valid: bool,
  pixel_x: u32,
  pixel_y: u32,
  // Direction from the surface point to the camera and the distance to it.
  to_camera: vec3<f32>,
  distance: f32,
  // Radiance times this and the number of photons gives the pixel value: the area of the surface per unit of raster area.
  area_weight: f32,
}

// Where a surface point lands on the image of the pinhole camera `cam_generate_ray` builds, and how much surface area a unit of
// raster area covers there (the pixel is one unit). Not valid behind the camera, outside the frame or outside the clip planes.
fn lt_camera_connection(position: vec3<f32>, geometric_normal: vec3<f32>) -> LtCameraConnection {
  var connection: LtCameraConnection;
  connection.valid = false;
  let offset_to_camera = kernel_params.camera_position - position;
  let distance = length(offset_to_camera);
  if (distance <= 1.0e-6) {
    return connection;
  }
  let to_camera = offset_to_camera / distance;
  let view = -to_camera;
  let forward = cam_safe_unit_axis(kernel_params.camera_forward, vec3<f32>(0.0, 0.0, -1.0));
  let depth_cosine = dot(view, forward);
  if (depth_cosine <= 1.0e-6) {
    return connection;
  }
  let depth = distance * depth_cosine;
  let near_plane = max(kernel_params.camera_near, 0.0);
  if (depth < near_plane || (kernel_params.camera_far > kernel_params.camera_near && depth > kernel_params.camera_far)) {
    return connection;
  }
  let right_axis = kernel_params.camera_right;
  let up_axis = kernel_params.camera_up;
  let right_length_sq = max(dot(right_axis, right_axis), 1.0e-20);
  let up_length_sq = max(dot(up_axis, up_axis), 1.0e-20);
  let sensor_x = dot(view, right_axis) / (depth_cosine * right_length_sq);
  let sensor_y = dot(view, up_axis) / (depth_cosine * up_length_sq);
  let width = f32(kernel_params.image_width);
  let height = f32(kernel_params.image_height);
  let raster_x = (sensor_x - 2.0 * kernel_params.lens_shift.x + 1.0) * 0.5 * width;
  let raster_y = (1.0 - sensor_y + 2.0 * kernel_params.lens_shift.y) * 0.5 * height;
  if (!(raster_x >= 0.0 && raster_x < width && raster_y >= 0.0 && raster_y < height)) {
    return connection;
  }
  let surface_cosine = abs(dot(geometric_normal, to_camera));
  // dA = d(solid angle) * dist^2 / cos(surface); d(solid angle) = |right| |up| / |w|^3 d(sensor), |w| = 1 / depth_cosine, and one raster
  // unit is (2 / width) * (2 / height) of sensor area.
  let area_weight = surface_cosine * width * height
    / (4.0 * sqrt(right_length_sq) * sqrt(up_length_sq) * depth_cosine * depth_cosine * depth_cosine * distance * distance);
  connection.valid = area_weight > 0.0 && area_weight < 1.0e30;
  connection.pixel_x = u32(raster_x);
  connection.pixel_y = u32(raster_y);
  connection.to_camera = to_camera;
  connection.distance = distance;
  connection.area_weight = area_weight;
  return connection;
}

fn lt_splat(pixel_x: u32, pixel_y: u32, value: vec3<f32>, rounding: vec3<f32>) {
  let clean = clamp(int_sanitize_radiance(value), vec3<f32>(0.0), vec3<f32>(LT_MAX_CHANNEL_CONTRIBUTION));
  // Stochastic rounding keeps the sum unbiased for contributions below one fixed point step.
  let fixed = vec3<u32>(floor(clean * LT_FIXED_POINT_SCALE + rounding));
  let base = (pixel_y * kernel_params.image_width + pixel_x) * 4u;
  atomicAdd(&caustic_splat[base], fixed.x);
  atomicAdd(&caustic_splat[base + 1u], fixed.y);
  atomicAdd(&caustic_splat[base + 2u], fixed.z);
}

fn int_trace_caustic_photon(pixel_x: u32, pixel_y: u32, sample_index: u32, photon_index: u32) {
  let emitter_count = kernel_params.emissive_triangle_count;
  if (!SCENE_HAS_EMISSIVE_TRIANGLES || emitter_count == 0u) {
    return;
  }
  let photons_per_sample = kernel_params.caustic_photons;
  let photon_key = vec3<u32>(
    pixel_x ^ (kernel_params.seed * 0x9E3779B9u + 0x68E31DA4u),
    pixel_y ^ (kernel_params.seed * 0x85EBCA6Bu + 0x3C6EF372u),
    sample_index * photons_per_sample + photon_index,
  );
  var draw_counter = 0u;
  let pick = lt_draw(photon_key, &draw_counter);
  let emitter_index = lgt_binary_search_emissive_cdf(pick.x, emitter_count);
  let emitter = emissive_triangles[emitter_index];
  if (emitter.selection_pdf <= 0.0 || emitter.area <= 0.0) {
    return;
  }
  let sqrt_u = sqrt(pick.y);
  let bary_u = 1.0 - sqrt_u;
  let bary_v = pick.z * sqrt_u;
  let start = emitter.p0 + emitter.edge1 * bary_u + emitter.edge2 * bary_v;

  // Both faces emit (a light sample uses |cos|), so a face is chosen at random and the direction pdf is cos / (2 pi).
  let direction_draw = lt_draw(photon_key, &draw_counter);
  let emitter_normal = emitter.geometric_normal * select(-1.0, 1.0, direction_draw.z < 0.5);
  var tangent = vec3<f32>(0.0);
  var bitangent = vec3<f32>(0.0);
  lgt_make_orthonormal_basis(emitter_normal, &tangent, &bitangent);
  let disk_radius = sqrt(direction_draw.x);
  let disk_angle = TWO_PI * direction_draw.y;
  let first_direction = normalize(
    tangent * (disk_radius * cos(disk_angle))
      + bitangent * (disk_radius * sin(disk_angle))
      + emitter_normal * sqrt(max(1.0 - direction_draw.x, 1.0e-8)),
  );

  let emitter_material = materials[emitter.material_index];
  var emitted = emitter.radiance;
  if (SCENE_HAS_EMISSION_MAP && emitter_material.emission_tex >= 0) {
    emitted = lgt_textured_emitter_radiance(emitter, bary_u, bary_v);
  }
  var throughput = emitted * (emitter.area * TWO_PI / emitter.selection_pdf);

  var wavelength_um = SPECTRAL_D_LINE_UM;
  var has_spectral_weight = false;
  if (SCENE_HAS_DISPERSION) {
    wavelength_um = spectral_wavelength_um(lt_draw(photon_key, &draw_counter).x);
  }

  let photon_total = f32(kernel_params.image_width) * f32(kernel_params.image_height)
    * f32(max(kernel_params.total_samples, 1u)) * f32(max(photons_per_sample, 1u));
  let visibility_mask = INSTANCE_VISIBILITY_DIFFUSE | INSTANCE_VISIBILITY_GLOSSY | INSTANCE_VISIBILITY_TRANSMISSION;

  var ray_origin = start;
  var ray_dir = first_direction;
  var ray_t_min = 0.0;
  var self_instance = emitter.instance_index;
  var self_triangle = emitter.triangle_index;
  var caster_crossings = 0u;
  var medium_sigma = vec3<f32>(0.0);
  var in_medium = false;
  var medium_stack_instances: array<u32, 4>;
  var medium_stack_sigmas: array<vec3<f32>, 4>;
  var medium_stack_depth = 0u;

  for (var vertex = 0u; vertex < LT_MAX_VERTICES; vertex += 1u) {
    let surface_hit = int_trace_closest_surface(ray_origin, ray_dir, ray_t_min, 1.0e30, visibility_mask, self_instance, self_triangle);
    if (surface_hit.hit == 0u) {
      return;
    }
    if (in_medium) {
      throughput *= exp(-medium_sigma * max(surface_hit.t - ray_t_min, 0.0));
    }
    let wo = -ray_dir;
    var point = int_build_shading_point(surface_hit, wo, vec2<f32>(0.0));
    var closure = closure_build(&point, wo, wavelength_um);
    let material = materials[point.material_index];
    let is_dispersive_glass = SCENE_HAS_DISPERSION
      && (material.transmission_weight > 0.0 || material.transmission_tex >= 0)
      && (material.flags & MATERIAL_FLAG_THIN_WALLED) == 0u
      && closure_material_dispersion(point.material_index) > 0.0;
    if (is_dispersive_glass && !has_spectral_weight) {
      throughput *= spectral_rgb_weight(wavelength_um);
      has_spectral_weight = true;
    }
    if (closure.lobe_count == 0u || closure.total_sample_weight <= 0.0) {
      return;
    }

    if (caster_crossings > 0u && int_closure_has_evaluable_lobe(&closure)) {
      let connection = lt_camera_connection(point.position, point.geometric_normal);
      let receives_light = lgt_links_match(
        point.light_group_mask_lo,
        point.light_group_mask_hi,
        emitter.light_group_mask_lo,
        emitter.light_group_mask_hi,
      );
      if (connection.valid && receives_light) {
        let bsdf = closure_eval(&closure, wo, connection.to_camera);
        if (bsdf.value.x > 0.0 || bsdf.value.y > 0.0 || bsdf.value.z > 0.0) {
          let shadow_origin = int_ray_offset_origin(&point, connection.to_camera);
          let camera_visibility = int_trace_shadow(
            shadow_origin,
            connection.to_camera,
            connection.distance,
            point.instance_index,
            point.triangle_index,
            INVALID_INDEX,
            INVALID_INDEX,
            0u,
            0u,
            0u,
          );
          let contribution = throughput * bsdf.value * camera_visibility * (connection.area_weight / photon_total);
          if (contribution.x > 0.0 || contribution.y > 0.0 || contribution.z > 0.0) {
            lt_splat(connection.pixel_x, connection.pixel_y, contribution, lt_draw(photon_key, &draw_counter).xyz);
          }
        }
      }
    }

    let step_draw = lt_draw(photon_key, &draw_counter);
    let bsdf_sample = closure_sample(&closure, wo, step_draw.xyz);
    if (bsdf_sample.pdf <= 0.0 || (bsdf_sample.eval.x <= 0.0 && bsdf_sample.eval.y <= 0.0 && bsdf_sample.eval.z <= 0.0)) {
      return;
    }
    if (bsdf_sample.sampled_lobe_type == LOBE_TRANSPARENT) {
      throughput *= bsdf_sample.eval / bsdf_sample.pdf;
      ray_t_min = surface_hit.t + max(kernel_params.ray_epsilon, 1.0e-6);
      self_instance = point.instance_index;
      self_triangle = point.triangle_index;
      continue;
    }
    if (!int_is_singular_bsdf_sample(&closure, &point, bsdf_sample)) {
      return;
    }
    throughput *= bsdf_sample.eval / bsdf_sample.pdf;

    let is_thin_walled = (material.flags & MATERIAL_FLAG_THIN_WALLED) != 0u;
    let cos_ng_wi = dot(point.geometric_normal, bsdf_sample.wi);
    let is_transmission = (bsdf_sample.sampled_lobe_type == LOBE_GLASS_GGX || bsdf_sample.sampled_lobe_type == LOBE_GLOSSY_GGX)
      && cos_ng_wi < 0.0;
    if (!is_thin_walled) {
      caster_crossings += 1u;
      if (is_transmission) {
        if (point.front_face != 0u) {
          int_medium_stack_push(
            &medium_stack_instances,
            &medium_stack_sigmas,
            &medium_stack_depth,
            point.instance_index,
            max(closure.absorption_sigma, vec3<f32>(0.0)),
          );
        } else {
          int_medium_stack_remove(&medium_stack_instances, &medium_stack_sigmas, &medium_stack_depth, point.instance_index);
        }
        if (medium_stack_depth > 0u) {
          medium_sigma = medium_stack_sigmas[medium_stack_depth - 1u];
        } else {
          medium_sigma = vec3<f32>(0.0);
        }
        in_medium = medium_sigma.x > 0.0 || medium_sigma.y > 0.0 || medium_sigma.z > 0.0;
      }
    }
    ray_origin = int_ray_offset_origin(&point, bsdf_sample.wi);
    ray_dir = bsdf_sample.wi;
    ray_t_min = 0.0;
    self_instance = point.instance_index;
    self_triangle = point.triangle_index;
  }
}

@compute @workgroup_size(8, 8, 1)
fn main(@builtin(global_invocation_id) global_id: vec3<u32>) {
  let pixel_x = global_id.x + kernel_params.tile_origin.x;
  let pixel_y = global_id.y + kernel_params.tile_origin.y;
  if (pixel_x >= kernel_params.image_width || pixel_y >= kernel_params.image_height) {
    return;
  }

  let pixel_index = pixel_y * kernel_params.image_width + pixel_x;
  let pixel_count = kernel_params.image_width * kernel_params.image_height;
  var stats = film_accumulation[3u * pixel_count + pixel_index];
  if (int_pixel_has_converged(stats)) {
    stats.z = 1.0;
    film_accumulation[3u * pixel_count + pixel_index] = stats;
    return;
  }

  let limit_bounce = kernel_params.max_bounces + 1u;
  let limit_diffuse = kernel_params.max_diffuse_bounces + 1u;
  let limit_glossy = kernel_params.max_glossy_bounces + 1u;
  let limit_transmission = kernel_params.max_transmission_bounces + 1u;
  let limit_volume = kernel_params.max_volume_bounces + 1u;
  let sample_count = max(kernel_params.samples_per_dispatch, 1u);
  let exposure = select(1.0, kernel_params.film_exposure, kernel_params.film_exposure > 0.0);
  let has_world_volume = SCENE_HAS_VOLUME && (kernel_params.kernel_flags & KERNEL_FLAG_HAS_VOLUME) != 0u && kernel_params.volume_density > 0.0;
  let filter_glossy_enabled = kernel_params.filter_glossy > 0.0;
  let inv_filter_glossy = select(1.0e30, 1.0 / max(kernel_params.filter_glossy, 1.0e-8), filter_glossy_enabled);

  // The running sums start from what the film holds and take one sample at a time in sample order. That is the same
  // sequence of float additions as adding every sample straight to the film, so the image does not depend on where one
  // dispatch ends and the next begins (summing a batch from zero first would regroup the additions per split).
  let film_radiance_and_depth = film_accumulation[pixel_index];
  var batch_radiance = film_radiance_and_depth.xyz;
  var batch_depth = film_radiance_and_depth.w;
  let film_albedo_lane = film_accumulation[pixel_count + pixel_index];
  let film_normal_lane = film_accumulation[2u * pixel_count + pixel_index];
  var batch_albedo = film_albedo_lane.xyz;
  var batch_normal = film_normal_lane.xyz;
  // The film sums, per sample, 1 where the camera path ends on the transparent background and 0 otherwise; resolve_image
  // turns the mean into alpha = 1 - mean. A kernel that never writes the lane (the bootstrap and legacy ones) reads alpha 1.
  var batch_background_coverage = film_albedo_lane.w;
  var taken_in_batch = 0u;

  // Per-path state lives outside the loops so that, with KERNEL_FLAG_PATH_REGENERATION, a path that ends is replaced by the
  // pixel's next sample at once instead of idling until the longest path of the dispatch ends. Without the flag a whole path
  // runs inside one iteration of the outer loop, which is the order of work before regeneration existed.
  let steps_per_iteration = select(int_path_step_limit(), 1u, (kernel_params.kernel_flags & KERNEL_FLAG_PATH_REGENERATION) != 0u);
  var rng = smp_init(pixel_x, pixel_y, kernel_params.sample_offset, kernel_params.seed);
  var next_sample = 0u;
  var path_active = false;
  var path_step = 0u;

  var ray_origin = vec3<f32>(0.0);
  var ray_dir = vec3<f32>(0.0);
  var ray_t_min = 0.0;
  var ray_t_max = 0.0;
  var ray_visibility = INSTANCE_VISIBILITY_CAMERA;
  var self_instance = INVALID_INDEX;
  var self_triangle = INVALID_INDEX;
  var ray_cone = vec2<f32>(0.0);

  var throughput = vec3<f32>(1.0);
  // The hero wavelength of the path in micrometres (drawn only when the scene has dispersion) and whether its colour is in the
  // throughput yet. Without dispersion the constant is the d line and nothing reads it.
  var path_wavelength_um = SPECTRAL_D_LINE_UM;
  var path_has_spectral_weight = false;
  var medium_sigma = vec3<f32>(0.0);
  var in_medium = false;
  var medium_stack_instances: array<u32, 4>;
  var medium_stack_sigmas: array<vec3<f32>, 4>;
  var medium_stack_depth = 0u;
  var is_camera_ray = true;
  // True while the path is the camera ray or has only passed straight through transparent surfaces and smooth glass transmission.
  // An escape then reads the environment at its camera strength. A diffuse, glossy, rough or reflection bounce and a volume scatter clear it.
  var camera_visible_environment = true;
  var is_transparent_bg_ray = false;
  var mis_skip = true;
  var prev_bsdf_pdf = 0.0;
  var min_ray_pdf = 1.0e30;
  var prev_recv_lo = 0xFFFFFFFFu;
  var prev_recv_hi = 0xFFFFFFFFu;
  var terminate_on_hit = false;
  var terminate_on_next_surface = false;
  // Caustic light tracing: whether the path left a surface vertex with a non-singular lobe, and how many smooth casters (not thin
  // sheets) it crossed since. An emitter reached with both set is the light the photon paths carry, so it counts nothing here.
  var lt_left_surface_vertex = false;
  var lt_caster_chain = 0u;

  var bounce = 0u;
  var diffuse_bounces = 0u;
  var glossy_bounces = 0u;
  var transmission_bounces = 0u;
  var volume_bounces = 0u;
  var transparent_bounces = 0u;

  var sample_radiance = vec3<f32>(0.0);
  var first_depth = 0.0;
  var first_albedo = vec3<f32>(0.0);
  var first_normal = vec3<f32>(0.0);
  var recorded_features = false;
  var first_background_coverage = 0.0;

  loop {
    if (!path_active) {
      if (next_sample >= sample_count) {
        break;
      }
      if (next_sample > 0u && int_pixel_has_converged(stats)) {
        stats.z = 1.0;
        break;
      }

      let sample_index = kernel_params.sample_offset + next_sample;
      next_sample += 1u;
      rng = smp_init(pixel_x, pixel_y, sample_index, kernel_params.seed);
      if (SCENE_HAS_GRID_VOLUME) {
        vg_begin_path(rng);
      }
      let filter_offset = flt_sample_offset(smp_next_2d(&rng));
      let lens_uv = smp_next_2d(&rng);
      let cam_ray = cam_generate_ray(pixel_x, pixel_y, filter_offset, lens_uv);

      ray_origin = cam_ray.origin;
      ray_dir = cam_ray.direction;
      ray_t_min = cam_ray.t_min;
      ray_t_max = cam_ray.t_max;
      ray_visibility = INSTANCE_VISIBILITY_CAMERA;
      self_instance = INVALID_INDEX;
      self_triangle = INVALID_INDEX;
      if (SCENE_HAS_TEXTURE_MIPS) {
        ray_cone = int_camera_ray_cone();
      }

      throughput = vec3<f32>(1.0);
      if (SCENE_HAS_DISPERSION) {
        path_wavelength_um = spectral_wavelength_um(smp_next_1d(&rng));
        path_has_spectral_weight = false;
      }
      medium_sigma = vec3<f32>(0.0);
      in_medium = false;
      medium_stack_depth = 0u;
      is_camera_ray = true;
      camera_visible_environment = true;
      is_transparent_bg_ray = (kernel_params.kernel_flags & KERNEL_FLAG_TRANSPARENT_BACKGROUND) != 0u;
      mis_skip = true;
      prev_bsdf_pdf = 0.0;
      min_ray_pdf = 1.0e30;
      prev_recv_lo = 0xFFFFFFFFu;
      prev_recv_hi = 0xFFFFFFFFu;
      terminate_on_hit = false;
      terminate_on_next_surface = false;
      lt_left_surface_vertex = false;
      lt_caster_chain = 0u;

      bounce = 0u;
      diffuse_bounces = 0u;
      glossy_bounces = 0u;
      transmission_bounces = 0u;
      volume_bounces = 0u;
      transparent_bounces = 0u;

      sample_radiance = vec3<f32>(0.0);
      first_depth = 0.0;
      first_albedo = vec3<f32>(0.0);
      first_normal = vec3<f32>(0.0);
      recorded_features = false;
      first_background_coverage = 0.0;
      path_step = 0u;
      path_active = true;

      if (FRAME_HAS_CAUSTIC_LIGHT_TRACING && kernel_params.caustic_photons > 0u) {
        for (var photon_index = 0u; photon_index < kernel_params.caustic_photons; photon_index += 1u) {
          int_trace_caustic_photon(pixel_x, pixel_y, sample_index, photon_index);
        }
      }
    }

    for (var iteration_step = 0u; iteration_step < steps_per_iteration; iteration_step += 1u) {
      // A `break` below ends the path. Only the places that go on to the next step set `path_active` again.
      path_active = false;
      if (path_step >= int_path_step_limit()) {
        break;
      }
      let step = path_step;
      path_step += 1u;
      let surface_hit = int_trace_closest_surface(
        ray_origin,
        ray_dir,
        ray_t_min,
        ray_t_max,
        ray_visibility,
        self_instance,
        self_triangle,
      );

      var volume_scattered = false;
      var volume_scatter_t = surface_hit.t;
      if (has_world_volume) {
        let overlap = int_volume_segment_overlap(ray_origin, ray_dir, ray_t_min, surface_hit.t);
        if (overlap.y > overlap.x) {
          smp_seek(&rng, step, SMP_SLOT_VOLUME_DISTANCE);
          let vol_u = smp_next_1d(&rng);
          let free_flight = -log(max(1.0 - vol_u, 1.0e-12)) / kernel_params.volume_density;
          let vol_len = overlap.y - overlap.x;
          if (free_flight < vol_len) {
            volume_scattered = true;
            volume_scatter_t = overlap.x + free_flight;
          }
        }
      }

      var grid_scattered = false;
      var phase_anisotropy = kernel_params.volume_anisotropy;
      if (SCENE_HAS_GRID_VOLUME && kernel_params.grid_volume_count > 0u) {
        var grid_emission = vec3<f32>(0.0);
        let grid_track = vg_track_segment(
          ray_origin,
          ray_dir,
          ray_t_min,
          select(surface_hit.t, volume_scatter_t, volume_scattered),
          &throughput,
          &grid_emission,
        );
        if (grid_emission.x > 0.0 || grid_emission.y > 0.0 || grid_emission.z > 0.0) {
          sample_radiance += int_clamp_contribution(grid_emission, i32(bounce) - 1);
        }
        if (grid_track.event == VG_EVENT_ABSORB) {
          break;
        }
        if (grid_track.event == VG_EVENT_SCATTER) {
          grid_scattered = true;
          volume_scattered = true;
          volume_scatter_t = grid_track.t;
          phase_anisotropy = grid_track.anisotropy;
        }
      }

      lgt_path_bounce = bounce;
      let segment_end_t = select(surface_hit.t, volume_scatter_t, volume_scattered);
      let analytic_emission = lgt_eval_analytic_lights_along_segment(
        ray_origin,
        ray_dir,
        ray_t_min,
        segment_end_t,
        is_camera_ray,
        mis_skip,
        prev_bsdf_pdf,
        prev_recv_lo,
        prev_recv_hi,
        in_medium,
        medium_sigma,
      );
      if (analytic_emission.x > 0.0 || analytic_emission.y > 0.0 || analytic_emission.z > 0.0) {
        sample_radiance += int_clamp_contribution(throughput * analytic_emission, i32(bounce) - 1);
      }

      if (volume_scattered) {
        if (terminate_on_hit || terminate_on_next_surface) {
          break;
        }
        if (in_medium) {
          throughput *= exp(-medium_sigma * max(volume_scatter_t - ray_t_min, 0.0));
        }
        if (!grid_scattered) {
          throughput *= kernel_params.volume_albedo;
        }
        let scatter_pos = ray_origin + ray_dir * volume_scatter_t;
        if (!recorded_features) {
          // Depth stays the distance to the first surface of the camera ray, which the trace above already found, so fog
          // does not pull the averaged depth short. A ray that hits no surface writes 0, as it does without fog.
          first_depth = select(0.0, surface_hit.t, surface_hit.hit != 0u);
          first_albedo = select(clamp(kernel_params.volume_albedo, vec3<f32>(0.0), vec3<f32>(1.0)), vec3<f32>(1.0), grid_scattered);
          first_normal = -ray_dir;
          recorded_features = true;
        }

        if (SCENE_HAS_ANALYTIC_LIGHTS && kernel_params.light_count > 0u) {
          smp_seek(&rng, step, SMP_SLOT_VOLUME_ANALYTIC_PICK);
          let light_samp = lgt_sample_analytic_light(scatter_pos, 0xFFFFFFFFu, 0xFFFFFFFFu, smp_next_1d(&rng), smp_next_2d(&rng));
          int_accumulate_volume_direct_sample(light_samp, scatter_pos, ray_dir, throughput, medium_sigma, in_medium, phase_anisotropy, bounce, transparent_bounces, &sample_radiance);
        }
        if (SCENE_HAS_ENV_IMPORTANCE && kernel_params.env_width > 0u && kernel_params.env_height > 0u && kernel_params.background_mis_weight > 0.0) {
          smp_seek(&rng, step, SMP_SLOT_VOLUME_ENVIRONMENT);
          let env_samp = lgt_sample_environment(scatter_pos, smp_next_4d(&rng));
          int_accumulate_volume_direct_sample(env_samp, scatter_pos, ray_dir, throughput, medium_sigma, in_medium, phase_anisotropy, bounce, transparent_bounces, &sample_radiance);
        }

        var phase_pdf = 0.0;
        smp_seek(&rng, step, SMP_SLOT_VOLUME_PHASE);
        let next_dir = int_sample_henyey_greenstein(ray_dir, phase_anisotropy, smp_next_2d(&rng), &phase_pdf);
        bounce += 1u;
        volume_bounces += 1u;
        if (bounce >= limit_bounce || volume_bounces >= limit_volume) {
          terminate_on_hit = true;
        }
        if (!terminate_on_hit && bounce > kernel_params.min_bounce_rr) {
          let survival = int_russian_roulette_survival(throughput);
          if (survival < 1.0) {
            smp_seek(&rng, step, SMP_SLOT_TERMINATE);
            if (smp_next_1d(&rng) >= survival) {
              break;
            }
            throughput /= survival;
          }
        }
        if (SCENE_HAS_TEXTURE_MIPS) {
          ray_cone = vec2<f32>(ray_cone.x + ray_cone.y * volume_scatter_t, ray_cone.y + 1.0);
        }
        ray_origin = scatter_pos;
        ray_dir = next_dir;
        ray_t_min = 0.0;
        ray_t_max = 1.0e30;
        ray_visibility = INSTANCE_VISIBILITY_VOLUME_SCATTER;
        self_instance = INVALID_INDEX;
        self_triangle = INVALID_INDEX;
        is_camera_ray = false;
        camera_visible_environment = false;
        is_transparent_bg_ray = false;
        mis_skip = false;
        prev_bsdf_pdf = phase_pdf;
        min_ray_pdf = min(phase_pdf, min_ray_pdf);
        prev_recv_lo = 0xFFFFFFFFu;
        prev_recv_hi = 0xFFFFFFFFu;
        lgt_remember_volume_mis_origin(scatter_pos, ray_dir);
        lt_left_surface_vertex = false;
        lt_caster_chain = 0u;
        path_active = true;
        continue;
      }

      if (surface_hit.hit == 0u) {
        let escaped = lgt_eval_escaped_ray(
          ray_dir,
          is_camera_ray,
          is_transparent_bg_ray,
          camera_visible_environment,
          mis_skip,
          prev_bsdf_pdf,
          prev_recv_lo,
          prev_recv_hi,
        );
        if (escaped.x > 0.0 || escaped.y > 0.0 || escaped.z > 0.0) {
          sample_radiance += int_clamp_contribution(throughput * escaped, i32(bounce) - 1);
        }
        // The flag stays true only until the first event (a bounce or a volume scatter clears it), so an escape that still sees
        // it set is a camera path that crossed nothing but transparent surfaces: it shows the background, alpha 0.
        if (is_transparent_bg_ray) {
          first_background_coverage = 1.0;
        }
        if (!recorded_features) {
          first_albedo = clamp(escaped, vec3<f32>(0.0), vec3<f32>(1.0));
          recorded_features = true;
        }
        break;
      }

      if (in_medium) {
        throughput *= exp(-medium_sigma * max(surface_hit.t - ray_t_min, 0.0));
      }

      let wo = -ray_dir;
      var point = int_build_shading_point(surface_hit, wo, ray_cone);
      var closure = closure_build(&point, wo, path_wavelength_um);
      let material = materials[point.material_index];
      // The path takes the colour of its wavelength where it first meets a dispersive glass; the mean of the weight is one, so
      // the paths that are not split by the glass keep the colour they had.
      let is_dispersive_glass = SCENE_HAS_DISPERSION
        && (material.transmission_weight > 0.0 || material.transmission_tex >= 0)
        && (material.flags & MATERIAL_FLAG_THIN_WALLED) == 0u
        && closure_material_dispersion(point.material_index) > 0.0;
      if (is_dispersive_glass && !path_has_spectral_weight) {
        throughput *= spectral_rgb_weight(path_wavelength_um);
        path_has_spectral_weight = true;
      }
      let is_pure_transparent = closure.lobe_count == 1u && closure.lobes[0].lobe_type == LOBE_TRANSPARENT;

      if (!recorded_features && !is_pure_transparent) {
        first_depth = surface_hit.t;
        first_albedo = closure_eval_albedo(&closure, wo);
        first_normal = closure_eval_normal(&closure);
        recorded_features = true;
      }

      if (!is_pure_transparent) {
        int_apply_filter_glossy(&closure, inv_filter_glossy, min_ray_pdf);
      }

      if (closure.emission.x > 0.0 || closure.emission.y > 0.0 || closure.emission.z > 0.0) {
        var emission_weight = lgt_emissive_surface_weight(
          point.emissive_index,
          surface_hit.t,
          ray_dir,
          is_camera_ray,
          mis_skip,
          prev_bsdf_pdf,
          prev_recv_lo,
          prev_recv_hi,
        );
        if (FRAME_HAS_CAUSTIC_LIGHT_TRACING && lt_left_surface_vertex && lt_caster_chain > 0u) {
          emission_weight = 0.0;
        }
        if (emission_weight > 0.0) {
          sample_radiance += int_clamp_contribution(throughput * closure.emission * emission_weight, i32(bounce) - 1);
        }
      }

      if (terminate_on_next_surface) {
        break;
      }

      if (terminate_on_hit) {
        if (closure.lobe_count > 0u && closure.lobes[0].lobe_type == LOBE_TRANSPARENT && closure.total_sample_weight > 0.0) {
          // `path_state_next` (kernel/integrator/path_state.h) counts the transparent surface it passes and sets
          // PATH_RAY_TERMINATE_ON_NEXT_SURFACE once the count reaches transparent_max_bounce, so the first
          // surface is always passed, also with a limit of 0. The break on terminate_on_next_surface above ends
          // the path at the next surface and the count never exceeds the limit here.
          {
            let trans_prob = clamp(closure.lobes[0].sample_weight / closure.total_sample_weight, 0.0, 1.0);
            smp_seek(&rng, step, SMP_SLOT_TRANSPARENT);
            if (trans_prob > 0.0 && smp_next_1d(&rng) < trans_prob) {
              transparent_bounces += 1u;
              if (transparent_bounces >= kernel_params.max_transparent_bounces) {
                terminate_on_next_surface = true;
              }
              throughput *= closure.lobes[0].weight / trans_prob;
              ray_t_min = surface_hit.t + max(kernel_params.ray_epsilon, 1.0e-6);
              self_instance = point.instance_index;
              self_triangle = point.triangle_index;
              path_active = true;
              continue;
            }
          }
        }
        break;
      }

      if (closure.lobe_count == 0u || closure.total_sample_weight <= 0.0) {
        break;
      }

      let surface_occlusion = select(1.0, closure_eval_occlusion(&point), SCENE_HAS_OCCLUSION_MAP);
      let picks_through_tree = lgt_use_light_tree() && (kernel_params.light_count + kernel_params.emissive_triangle_count) > 0u;
      let closure_has_transmission = (SCENE_HAS_GLASS || SCENE_HAS_DIFFUSE_TRANSMISSION) && int_closure_has_transmission(&closure);
      // The white-noise sampler hands out draws in order, not by slot, so skipping the loop would shift the draws that follow it.
      let pick_one_shadow_ray = (kernel_params.kernel_flags & KERNEL_FLAG_SHADOW_RAY_PICK) != 0u;
      var candidate_samples: array<LgtDirectSample, 3>;
      var candidate_unshadowed = array<vec3<f32>, 3>(vec3<f32>(0.0), vec3<f32>(0.0), vec3<f32>(0.0));
      let direct_source_count = select(0u, 3u, rng.use_sobol_burley == 0u || int_closure_has_evaluable_lobe(&closure));
      for (var direct_source = 0u; direct_source < direct_source_count; direct_source += 1u) {
        if ((kernel_params.kernel_flags & KERNEL_FLAG_TEST_BSDF_ONLY) != 0u) {
          break;
        }
        var direct_sample: LgtDirectSample;
        direct_sample.valid = 0u;
        direct_sample.pdf = 0.0;
        if (direct_source == 0u && picks_through_tree) {
          smp_seek(&rng, step, SMP_SLOT_ANALYTIC_PICK);
          let tree_pick_u = smp_next_1d(&rng);
          let tree_sample_uv = smp_next_2d(&rng);
          direct_sample = lgt_sample_tree_emitter(&point, point.shading_normal, closure_has_transmission, tree_pick_u, tree_sample_uv);
        } else if (direct_source == 1u && picks_through_tree) {
          continue;
        } else if (direct_source == 0u) {
          if (SCENE_HAS_ANALYTIC_LIGHTS && kernel_params.light_count > 0u) {
            smp_seek(&rng, step, SMP_SLOT_ANALYTIC_PICK);
            direct_sample = lgt_sample_analytic_light(
              point.position,
              point.light_group_mask_lo,
              point.light_group_mask_hi,
              smp_next_1d(&rng),
              smp_next_2d(&rng),
            );
          }
        } else if (direct_source == 1u) {
          if (SCENE_HAS_EMISSIVE_TRIANGLES && kernel_params.emissive_triangle_count > 0u) {
            smp_seek(&rng, step, SMP_SLOT_EMISSIVE_PICK);
            direct_sample = lgt_sample_emissive_triangle(&point, smp_next_1d(&rng), smp_next_2d(&rng));
          }
        } else {
          if (SCENE_HAS_ENV_IMPORTANCE && kernel_params.env_width > 0u && kernel_params.env_height > 0u && kernel_params.background_mis_weight > 0.0) {
            smp_seek(&rng, step, SMP_SLOT_ENVIRONMENT);
            direct_sample = lgt_sample_environment(point.position, smp_next_4d(&rng));
            if (SCENE_HAS_OCCLUSION_MAP) {
              direct_sample.radiance *= surface_occlusion;
            }
          }
        }
        if (pick_one_shadow_ray) {
          candidate_samples[direct_source] = direct_sample;
          candidate_unshadowed[direct_source] = int_direct_sample_unshadowed(direct_sample, &closure, wo, throughput, medium_sigma, in_medium);
        } else {
          int_accumulate_direct_sample(direct_sample, &closure, &point, wo, throughput, medium_sigma, in_medium, bounce, transparent_bounces, &sample_radiance);
        }
      }
      if (pick_one_shadow_ray && direct_source_count > 0u) {
        smp_seek(&rng, step, SMP_SLOT_SHADOW_PICK);
        int_accumulate_picked_direct_sample(&candidate_samples, &candidate_unshadowed, &point, smp_next_1d(&rng), bounce, transparent_bounces, &sample_radiance);
      }

      smp_seek(&rng, step, SMP_SLOT_SURFACE_BSDF);
      let bsdf_sample = closure_sample(&closure, wo, smp_next_3d(&rng));
      if (bsdf_sample.pdf <= 0.0 || (bsdf_sample.eval.x <= 0.0 && bsdf_sample.eval.y <= 0.0 && bsdf_sample.eval.z <= 0.0)) {
        break;
      }

      if (bsdf_sample.sampled_lobe_type == LOBE_TRANSPARENT) {
        // As above: `path_state_next` passes the transparent surface and then terminates on the next surface
        // when the count reaches transparent_max_bounce, with a limit of 0 as well (its FIXME note).
        transparent_bounces += 1u;
        if (transparent_bounces >= kernel_params.max_transparent_bounces) {
          terminate_on_next_surface = true;
        }
        throughput *= bsdf_sample.eval / bsdf_sample.pdf;
        ray_t_min = surface_hit.t + max(kernel_params.ray_epsilon, 1.0e-6);
        self_instance = point.instance_index;
        self_triangle = point.triangle_index;
        path_active = true;
        continue;
      }

      let is_singular = int_is_singular_bsdf_sample(&closure, &point, bsdf_sample);
      throughput *= bsdf_sample.eval / bsdf_sample.pdf;
      if (SCENE_HAS_OCCLUSION_MAP) {
        let is_singular_transmission = is_singular
          && bsdf_sample.sampled_lobe_type == LOBE_GLASS_GGX
          && dot(point.geometric_normal, bsdf_sample.wi) < 0.0;
        if (!is_singular_transmission) {
          throughput *= surface_occlusion;
        }
      }
      if (FRAME_HAS_CAUSTIC_LIGHT_TRACING) {
        if (!is_singular) {
          lt_left_surface_vertex = true;
          lt_caster_chain = 0u;
        } else if ((material.flags & MATERIAL_FLAG_THIN_WALLED) == 0u) {
          lt_caster_chain += 1u;
        }
      }

      bounce += 1u;
      let cos_ng_wi = dot(point.geometric_normal, bsdf_sample.wi);
      // Cycles counts a sample of the translucent lobe as a transmission bounce, and like a thin-walled sheet it leaves the medium alone.
      let is_diffuse_transmission = bsdf_sample.sampled_lobe_type == LOBE_DIFFUSE_TRANSMISSION;
      let is_transmission = ((bsdf_sample.sampled_lobe_type == LOBE_GLASS_GGX || bsdf_sample.sampled_lobe_type == LOBE_GLOSSY_GGX) && cos_ng_wi < 0.0)
        || is_diffuse_transmission;

      if (is_transmission) {
        transmission_bounces += 1u;
        ray_visibility = INSTANCE_VISIBILITY_TRANSMISSION;
        if (is_diffuse_transmission) {
          // Cycles labels the translucent sample transmit and diffuse: path_state_next adds the diffuse visibility to the
          // transmission one, and leaves the diffuse bounce counter alone.
          ray_visibility |= INSTANCE_VISIBILITY_DIFFUSE;
        }
        if (transmission_bounces >= limit_transmission) {
          terminate_on_hit = true;
        }
        if ((material.flags & MATERIAL_FLAG_THIN_WALLED) == 0u && !is_diffuse_transmission) {
          if (point.front_face != 0u) {
            int_medium_stack_push(
              &medium_stack_instances,
              &medium_stack_sigmas,
              &medium_stack_depth,
              point.instance_index,
              max(closure.absorption_sigma, vec3<f32>(0.0)),
            );
          } else {
            int_medium_stack_remove(&medium_stack_instances, &medium_stack_sigmas, &medium_stack_depth, point.instance_index);
          }
          // The current medium is the innermost entry; an empty stack is vacuum.
          if (medium_stack_depth > 0u) {
            medium_sigma = medium_stack_sigmas[medium_stack_depth - 1u];
          } else {
            medium_sigma = vec3<f32>(0.0);
          }
          in_medium = medium_sigma.x > 0.0 || medium_sigma.y > 0.0 || medium_sigma.z > 0.0;
        }
      } else if (bsdf_sample.sampled_lobe_type == LOBE_DIFFUSE || bsdf_sample.sampled_lobe_type == LOBE_SHEEN) {
        diffuse_bounces += 1u;
        ray_visibility = INSTANCE_VISIBILITY_DIFFUSE;
        if (diffuse_bounces >= limit_diffuse) {
          terminate_on_hit = true;
        }
      } else {
        glossy_bounces += 1u;
        ray_visibility = INSTANCE_VISIBILITY_GLOSSY;
        if (glossy_bounces >= limit_glossy) {
          terminate_on_hit = true;
        }
      }

      if (bounce >= limit_bounce) {
        terminate_on_hit = true;
      }

      if (!terminate_on_hit && bounce > kernel_params.min_bounce_rr) {
        let survival = int_russian_roulette_survival(throughput);
        if (survival < 1.0) {
          smp_seek(&rng, step, SMP_SLOT_TERMINATE);
          if (smp_next_1d(&rng) >= survival) {
            break;
          }
          throughput /= survival;
        }
      }

      if (SCENE_HAS_TEXTURE_MIPS) {
        ray_cone = vec2<f32>(
          ray_cone.x + ray_cone.y * surface_hit.t,
          ray_cone.y + int_bounce_cone_spread(&closure, bsdf_sample.sampled_lobe_type),
        );
      }
      ray_origin = int_ray_offset_origin(&point, bsdf_sample.wi);
      ray_dir = bsdf_sample.wi;
      ray_t_min = 0.0;
      ray_t_max = 1.0e30;
      self_instance = point.instance_index;
      self_triangle = point.triangle_index;
      camera_visible_environment = camera_visible_environment && is_transmission && !is_diffuse_transmission && is_singular;
      is_camera_ray = false;
      is_transparent_bg_ray = false;
      min_ray_pdf = min(bsdf_sample.pdf, min_ray_pdf);
      // A shadow ray crosses a smooth thin pane (int_thin_glass_shadow_transmittance), so the surface behind it already
      // takes a light sample through the pane. The ray that crosses the pane by its BSDF keeps the MIS state of that surface
      // and does not start a new one, as Cycles does for its transparent closure; resetting it would count a light twice.
      let crosses_smooth_thin_pane = SCENE_HAS_GLASS
        && (material.flags & MATERIAL_FLAG_THIN_WALLED) != 0u
        && is_singular
        && bsdf_sample.sampled_lobe_type == LOBE_GLOSSY_GGX
        && cos_ng_wi < 0.0;
      if (!crosses_smooth_thin_pane) {
        mis_skip = is_singular;
        prev_bsdf_pdf = bsdf_sample.pdf;
        prev_recv_lo = point.light_group_mask_lo;
        prev_recv_hi = point.light_group_mask_hi;
        lgt_remember_mis_origin(point.position, point.shading_normal, closure_has_transmission, picks_through_tree);
      }
      path_active = true;
    }

    if (!path_active) {
      let exposed = int_sanitize_radiance(sample_radiance * exposure);
      let lum = int_luminance(exposed);
      batch_radiance += exposed;
      batch_depth += select(0.0, first_depth, first_depth >= 0.0 && first_depth < 1.0e29);
      batch_albedo += int_sanitize_radiance(first_albedo);
      batch_normal += first_normal;
      batch_background_coverage += first_background_coverage;
      stats.x += lum;
      stats.y += lum * lum;
      stats.w += 1.0;
      taken_in_batch += 1u;
    }
  }

  if (taken_in_batch > 0u) {
    film_accumulation[pixel_index] = vec4<f32>(batch_radiance, batch_depth);
    film_accumulation[pixel_count + pixel_index] = vec4<f32>(batch_albedo, batch_background_coverage);
    film_accumulation[2u * pixel_count + pixel_index] = vec4<f32>(batch_normal, film_normal_lane.w);
    film_accumulation[3u * pixel_count + pixel_index] = stats;
  }
}
