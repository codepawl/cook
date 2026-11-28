// Material occlusionMap attenuates indirect sky and bounce lighting while leaving direct point/sun light untouched (cook#71).
import assert from 'node:assert/strict';
import { test } from 'node:test';

import { buildNativeInputV2, findNativeAddon, traceNative } from '../../index.mjs';
import { STRUCT_STRIDES_V2 } from '../../pack-input-v2.mjs';
import { panelGeometry, placement } from '../../tools/dispersion-scenes.mjs';
import { pinholeCamera } from '../../tools/make-fixture-pack.mjs';

function skipReason() {
  try {
    return findNativeAddon() === null
      ? 'the native addon is not built (run `node build.mjs`, needs Rust and a Vulkan adapter with ray queries)'
      : false;
  } catch (environmentError) {
    return environmentError.message;
  }
}
const skip = skipReason();

const WIDTH = 32;
const HEIGHT = 32;

function asInstance(geometry, matrix, materialIndex) {
  return {
    geometry: {
      positions: Float32Array.from(geometry.positions),
      normals: Float32Array.from(geometry.normals),
      indices: Uint32Array.from(geometry.indices),
      uvs: Float32Array.from([0, 0, 1, 0, 1, 1, 0, 1]),
    },
    matrix,
    materialIndex,
  };
}

function makeConstantTexture(valueByte) {
  const data = new Uint8Array(4 * 4 * 4);
  for (let i = 0; i < 4 * 4; i += 1) {
    data[i * 4] = valueByte;
    data[i * 4 + 1] = valueByte;
    data[i * 4 + 2] = valueByte;
    data[i * 4 + 3] = 255;
  }
  return { width: 4, height: 4, data, wrap: 'repeat' };
}

function makeSolidEnvironment(rgb, intensity = 1) {
  const width = 4;
  const height = 2;
  const data = new Float32Array(width * height * 4);
  for (let i = 0; i < width * height; i += 1) {
    data[i * 4] = rgb[0];
    data[i * 4 + 1] = rgb[1];
    data[i * 4 + 2] = rgb[2];
    data[i * 4 + 3] = 1;
  }
  return { width, height, channels: 4, data, intensity };
}

function centerMean(rgba) {
  let sum = 0;
  let count = 0;
  for (let y = 10; y < 22; y += 1) {
    for (let x = 10; x < 22; x += 1) {
      const pixelOffset = (y * WIDTH + x) * 4;
      sum += (rgba[pixelOffset] + rgba[pixelOffset + 1] + rgba[pixelOffset + 2]) / 3;
      count += 1;
    }
  }
  return sum / count;
}

function meanRmse(first, second) {
  let squared = 0;
  let count = 0;
  for (let offset = 0; offset < first.length; offset += 4) {
    for (let channel = 0; channel < 3; channel += 1) {
      const diff = first[offset + channel] - second[offset + channel];
      squared += diff * diff;
      count += 1;
    }
  }
  return Math.sqrt(squared / count);
}

test('occlusionMap packs into extension records only when active and validates strength', () => {
  const camera = pinholeCamera({ eye: [0, 0, 2], target: [0, 0, 0], fieldOfViewDegrees: 45, width: 16, height: 16 });
  const instances = [asInstance(panelGeometry(1, 1), placement({ translation: [0, 0, 0] }), 0)];
  const occlusionTexture = makeConstantTexture(64);

  const plain = buildNativeInputV2({ materials: [{ color: [0.8, 0.8, 0.8], roughness: 1 }], instances }, camera, {
    width: 16,
    height: 16,
    samples: 1,
  });
  assert.equal(plain.materials.byteLength, STRUCT_STRIDES_V2.material);

  const zeroStrength = buildNativeInputV2(
    { materials: [{ color: [0.8, 0.8, 0.8], roughness: 1, occlusionMap: occlusionTexture, occlusionStrength: 0 }], instances },
    camera,
    { width: 16, height: 16, samples: 1 },
  );
  assert.equal(zeroStrength.materials.byteLength, STRUCT_STRIDES_V2.material);

  const occluded = buildNativeInputV2(
    { materials: [{ color: [0.8, 0.8, 0.8], roughness: 1, occlusionMap: occlusionTexture, occlusionStrength: 0.75 }], instances },
    camera,
    { width: 16, height: 16, samples: 1 },
  );
  assert.equal(occluded.materials.byteLength, 2 * STRUCT_STRIDES_V2.material);
  const extI32 = new Int32Array(occluded.materials.buffer, occluded.materials.byteOffset + STRUCT_STRIDES_V2.material, STRUCT_STRIDES_V2.material / 4);
  const extF32 = new Float32Array(occluded.materials.buffer, occluded.materials.byteOffset + STRUCT_STRIDES_V2.material, STRUCT_STRIDES_V2.material / 4);
  assert.ok(extI32[52] >= 1, 'base_color_tex stores texture index + 1');
  assert.ok(Math.abs(extF32[5] - 0.75) < 1e-6, 'ior stores occlusionStrength');

  assert.throws(
    () =>
      buildNativeInputV2(
        { materials: [{ color: [0.8, 0.8, 0.8], occlusionMap: occlusionTexture, occlusionStrength: 1.5 }], instances },
        camera,
        { width: 16, height: 16, samples: 1 },
      ),
    RangeError,
  );
});

test('occlusionMap leaves direct point lighting unchanged and scales sky indirect lighting', { skip }, () => {
  const camera = pinholeCamera({ eye: [0, 0, 2], target: [0, 0, 0], fieldOfViewDegrees: 45, width: WIDTH, height: HEIGHT });
  const quarterTexture = makeConstantTexture(64); // 64 / 255 ~= 0.251
  const blackTexture = makeConstantTexture(0);

  const renderQuad = (material, extraScene) => {
    const scene = {
      materials: [{ color: [0.8, 0.8, 0.8], roughness: 1, metallic: 0, doubleSided: true, ...material }],
      instances: [asInstance(panelGeometry(2, 2), placement({ translation: [0, 0, 0] }), 0)],
      ...extraScene,
    };
    const options = { width: WIDTH, height: HEIGHT, samples: 16, seed: 3, bounces: 2, backgroundColor: [0, 0, 0] };
    return traceNative(buildNativeInputV2(scene, camera, options), {
      width: WIDTH,
      height: HEIGHT,
      samples: 16,
      kernel: 'cycles',
    }).rgba;
  };

  // Direct point light only: even with black occlusionMap (0.0) at strength 1, direct light is untouched.
  const pointScene = {
    lights: { points: [{ position: [0, 0, 2], color: [1, 1, 1], intensity: 12, radius: 0 }] },
  };
  const directPlain = renderQuad({}, pointScene);
  const directOccluded = renderQuad({ occlusionMap: blackTexture, occlusionStrength: 1 }, pointScene);
  assert.ok(meanRmse(directPlain, directOccluded) < 1e-3, 'direct point light must not be attenuated by occlusionMap');

  // Sky-only indirect illumination: 0.25 occlusion dims brightness to ~0.25x, strength 0 matches unoccluded.
  const skyScene = { environment: makeSolidEnvironment([1, 1, 1], 1.5) };
  const skyPlain = renderQuad({}, skyScene);
  const skyQuarter = renderQuad({ occlusionMap: quarterTexture, occlusionStrength: 1 }, skyScene);
  const skyZeroStrength = renderQuad({ occlusionMap: quarterTexture, occlusionStrength: 0 }, skyScene);

  const ratio = centerMean(skyQuarter) / centerMean(skyPlain);
  assert.ok(ratio > 0.20 && ratio < 0.31, `expected sky brightness ratio ~0.251, got ${ratio}`);
  assert.ok(meanRmse(skyPlain, skyZeroStrength) < 1e-3, 'occlusionStrength 0 must match unoccluded sky');
});
