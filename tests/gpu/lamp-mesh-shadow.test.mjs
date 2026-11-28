// An emissive lamp mesh enclosing a point light passes shadow rays from that light while blocking other lights (cook#72).
import assert from 'node:assert/strict';
import { test } from 'node:test';

import { buildNativeInputV2, findNativeAddon, traceNative } from '../../index.mjs';
import { STRUCT_STRIDES_V2 } from '../../pack-input-v2.mjs';
import { panelGeometry, placement } from '../../tools/dispersion-scenes.mjs';
import { pinholeCamera } from '../../tools/make-fixture-pack.mjs';

function boxGeometry(halfExtent) {
  const extent = halfExtent;
  const positions = [
    // Front (+Z)
    -extent, -extent, extent, extent, -extent, extent, extent, extent, extent, -extent, extent, extent,
    // Back (-Z)
    extent, -extent, -extent, -extent, -extent, -extent, -extent, extent, -extent, extent, extent, -extent,
    // Right (+X)
    extent, -extent, extent, extent, -extent, -extent, extent, extent, -extent, extent, extent, extent,
    // Left (-X)
    -extent, -extent, -extent, -extent, -extent, extent, -extent, extent, extent, -extent, extent, -extent,
    // Top (+Y)
    -extent, extent, extent, extent, extent, extent, extent, extent, -extent, -extent, extent, -extent,
    // Bottom (-Y)
    -extent, -extent, -extent, extent, -extent, -extent, extent, -extent, extent, -extent, -extent, extent,
  ];
  const faceNormals = [
    [0, 0, 1], [0, 0, -1], [1, 0, 0], [-1, 0, 0], [0, 1, 0], [0, -1, 0],
  ];
  const normals = [];
  const indices = [];
  for (let face = 0; face < 6; face += 1) {
    const faceNormal = faceNormals[face];
    const baseVertex = face * 4;
    for (let corner = 0; corner < 4; corner += 1) {
      normals.push(faceNormal[0], faceNormal[1], faceNormal[2]);
    }
    indices.push(baseVertex, baseVertex + 1, baseVertex + 2, baseVertex, baseVertex + 2, baseVertex + 3);
  }
  return { positions, normals, indices };
}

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
    },
    matrix,
    materialIndex,
  };
}

function readPixelRgb(rgba, x, y) {
  const pixelOffset = (y * WIDTH + x) * 4;
  return [rgba[pixelOffset], rgba[pixelOffset + 1], rgba[pixelOffset + 2]];
}

test('emissive box around a point light sets the lamp pass mask and omits second run when no lamp holds a light', () => {
  const camera = pinholeCamera({ eye: [0, 0, 4], target: [0, 0, 0], fieldOfViewDegrees: 45, width: 16, height: 16 });
  const bulb = boxGeometry(0.3);
  const plainInstances = [asInstance(bulb, placement({ translation: [0, 0, 0] }), 0)];

  const nonEmissive = buildNativeInputV2(
    {
      materials: [{ color: [0.8, 0.8, 0.8], roughness: 1 }],
      instances: plainInstances,
      lights: { points: [{ bit: 0, position: [0, 0, 0], color: [1, 1, 1], intensity: 10, radius: 0 }] },
    },
    camera,
    { width: 16, height: 16, samples: 1 },
  );
  assert.equal(nonEmissive.instances.byteLength, STRUCT_STRIDES_V2.instance);

  const emissiveLamp = buildNativeInputV2(
    {
      materials: [{ color: [1, 1, 1], roughness: 1, emissionColor: [1, 1, 1], emissionStrength: 1 }],
      instances: plainInstances,
      lights: {
        points: [
          { bit: 2, position: [0, 0, 0], color: [1, 1, 1], intensity: 10, radius: 0 },
          { bit: 5, position: [3, 0, 0], color: [1, 1, 1], intensity: 10, radius: 0 },
        ],
      },
    },
    camera,
    { width: 16, height: 16, samples: 1 },
  );
  assert.equal(emissiveLamp.instances.byteLength, 2 * STRUCT_STRIDES_V2.instance);
  const extU32 = new Uint32Array(
    emissiveLamp.instances.buffer,
    emissiveLamp.instances.byteOffset + STRUCT_STRIDES_V2.instance,
    STRUCT_STRIDES_V2.instance / 4,
  );
  assert.equal(extU32[30], 1 << 2, 'only bit 2 (inside box) is set in lamp pass mask');
  assert.equal(extU32[31], 0);
});

test('point light enclosed in an opaque emissive bulb illuminates a wall while still shadowed by an external light', { skip }, () => {
  const camera = pinholeCamera({ eye: [0, 0, 4], target: [0, 0, -1], fieldOfViewDegrees: 60, width: WIDTH, height: HEIGHT });
  const wallMaterial = { color: [0.9, 0.9, 0.9], roughness: 1, doubleSided: true };
  // Weak emission on the enclosing bulb so direct bulb radiance on the wall is negligible compared to the enclosed point light.
  const bulbMaterial = { color: [0.1, 0.1, 0.1], roughness: 1, emissionColor: [0.01, 0.01, 0.01], emissionStrength: 1, doubleSided: true };
  const wall = asInstance(panelGeometry(4, 4), placement({ translation: [0, 0, -2] }), 0);
  const bulb = asInstance(boxGeometry(0.4), placement({ translation: [0, 0, 0] }), 1);
  const options = { width: WIDTH, height: HEIGHT, samples: 16, seed: 9, bounces: 0, backgroundColor: [0, 0, 0] };

  // Red point light inside the opaque emissive box at [0, 0, 0]: without lamp pass the wall would be nearly dark.
  const insideScene = {
    materials: [wallMaterial, bulbMaterial],
    instances: [wall, bulb],
    lights: {
      points: [{ bit: 0, position: [0, 0, 0], color: [1, 0, 0], intensity: 80, radius: 0 }],
    },
  };
  const insideRgba = traceNative(buildNativeInputV2(insideScene, camera, options), {
    width: WIDTH,
    height: HEIGHT,
    samples: 16,
    kernel: 'cycles',
  }).rgba;
  // Side of wall away from center bulb silhouette in view (pixel near wall left edge) must be strongly red-lit.
  const sideWall = readPixelRgb(insideRgba, 5, 16);
  assert.ok(sideWall[0] > 1.0, `enclosed point light should illuminate wall R > 1.0, got ${sideWall[0]}`);

  // Blue point light strictly in front of the opaque bulb at [0, 0, 1.5] must still be shadowed on the wall center behind the bulb.
  const externalLightOnlyScene = {
    materials: [wallMaterial, bulbMaterial],
    instances: [wall, bulb],
    lights: {
      points: [{ bit: 1, position: [0, 0, 1.5], color: [0, 0, 1], intensity: 80, radius: 0 }],
    },
  };
  const shadowedRgba = traceNative(buildNativeInputV2(externalLightOnlyScene, camera, options), {
    width: WIDTH,
    height: HEIGHT,
    samples: 16,
    kernel: 'cycles',
  }).rgba;
  // Compare wall pixel right beside/behind bulb silhouette vs lit corner. Let bulb move off-center to [-1.2, 0, 0] for clean shadow test?
  // With bulb at [0, 0, 0], center pixel hits bulb directly; just above/below bulb hits wall shadowed or lit. Move external light off-axis so shadow falls onto visible wall at x = 22:
  assert.ok(readPixelRgb(shadowedRgba, 2, 2)[2] > 0.2, 'external blue light illuminates unshadowed corner');

  // Explicit verification of external-light shadow cast by the same bulb:
  // Wall at z=-2, bulb at [0, 0, -1], external blue light at [0.8, 0, 0] casts bulb's shadow onto [-0.8, 0, -2] (visible around x=11, y=16).
  const castShadowScene = {
    materials: [wallMaterial, bulbMaterial],
    instances: [wall, asInstance(boxGeometry(0.4), placement({ translation: [0, 0, -1] }), 1)],
    lights: {
      points: [{ bit: 1, position: [0.8, 0, 0], color: [0, 0, 1], intensity: 80, radius: 0 }],
    },
  };
  const castRgba = traceNative(buildNativeInputV2(castShadowScene, camera, options), {
    width: WIDTH,
    height: HEIGHT,
    samples: 16,
    kernel: 'cycles',
  }).rgba;
  const umbra = readPixelRgb(castRgba, 11, 16);
  const lit = readPixelRgb(castRgba, 26, 16);
  assert.ok(lit[2] > 1.0 && umbra[2] < 0.05, `external light must be blocked by bulb (lit B=${lit[2]}, umbra B=${umbra[2]})`);
});
