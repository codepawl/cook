// Shows a flat cameraBackground on camera-visible escapes while keeping the HDRI and sun for lighting (cook#70).
import assert from 'node:assert/strict';
import { test } from 'node:test';

import {
  buildNativeInputV2,
  findNativeAddon,
  traceNative,
  upgradeNativeInputV1ToV2,
} from '../../index.mjs';
import { buildNativeV1Tables } from '../../pack-input.mjs';
import { KERNEL_FLAG_FLAT_CAMERA_BACKGROUND } from '../../pack-input-v2.mjs';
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
const SAMPLES = 8;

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

function makeSolidEnvironment(width, height, rgb, intensity = 1) {
  const data = new Float32Array(width * height * 4);
  for (let i = 0; i < width * height; i += 1) {
    data[i * 4] = rgb[0];
    data[i * 4 + 1] = rgb[1];
    data[i * 4 + 2] = rgb[2];
    data[i * 4 + 3] = 1;
  }
  return { width, height, channels: 4, data, intensity };
}

function readPixelRgb(rgba, width, x, y) {
  const pixelOffset = (y * width + x) * 4;
  return [rgba[pixelOffset], rgba[pixelOffset + 1], rgba[pixelOffset + 2]];
}

test('cameraBackground sets the flat background flag, appends one texel and leaves omitted scenes unchanged', () => {
  const environment = makeSolidEnvironment(4, 2, [0.2, 0.7, 0.4], 1);
  const camera = pinholeCamera({ eye: [0, 0, 3], target: [0, 0, 0], fieldOfViewDegrees: 60, width: 16, height: 16 });
  const scene = {
    environment,
    materials: [{ color: [0.9, 0.9, 0.9], roughness: 1 }],
    instances: [asInstance(panelGeometry(0.4, 0.4), placement({ translation: [0, 0, 0] }), 0)],
  };

  const plain = buildNativeInputV2(scene, camera, { width: 16, height: 16, samples: 1 });
  const plainFlags = new Uint32Array(plain.kernelParams.buffer, plain.kernelParams.byteOffset + 32, 1)[0];
  assert.equal(plainFlags & KERNEL_FLAG_FLAT_CAMERA_BACKGROUND, 0);
  assert.equal(plain.environmentTexels.length, (2 * 4 * 2 + 2) * 4);

  const flatColor = [0.05, 0.1, 0.25];
  const withFlat = buildNativeInputV2({ ...scene, cameraBackground: flatColor }, camera, {
    width: 16,
    height: 16,
    samples: 1,
  });
  const flatFlags = new Uint32Array(withFlat.kernelParams.buffer, withFlat.kernelParams.byteOffset + 32, 1)[0];
  assert.equal(flatFlags, plainFlags | KERNEL_FLAG_FLAT_CAMERA_BACKGROUND);
  assert.equal(withFlat.environmentTexels.length, plain.environmentTexels.length + 4);
  const tailOffset = plain.environmentTexels.length;
  assert.ok(Math.abs(withFlat.environmentTexels[tailOffset] - flatColor[0]) < 1e-6);
  assert.ok(Math.abs(withFlat.environmentTexels[tailOffset + 1] - flatColor[1]) < 1e-6);
  assert.ok(Math.abs(withFlat.environmentTexels[tailOffset + 2] - flatColor[2]) < 1e-6);

  const v1Pack = {
    packLights: () => ({ count: 0, table: { data: new Float32Array(0) } }),
    packEnvironment: () => null,
    packTriangles: () => ({ data: new Float32Array(0) }),
    packAtlas: () => ({ data: new Uint8Array(4), width: 1, height: 1 }),
    packMaterials: () => ({ data: new Float32Array(40) }),
    sceneUsesSubsurface: () => false,
    packSubsurface: () => ({ data: new Float32Array(0) }),
  };
  const v1Scene = {
    materials: [{ color: [0.9, 0.9, 0.9], roughness: 1 }],
    lights: { sun: null, points: [], spots: [], areas: [] },
    environment: null,
    surfaceOffset: 1e-4,
    farDistance: 100,
    bvh: { triangleOrder: [] },
  };
  const v1Tables = buildNativeV1Tables(v1Scene, camera, { width: 16, height: 16, samples: 1 }, v1Pack);
  const upgraded = upgradeNativeInputV1ToV2(v1Tables, { cameraBackground: flatColor });
  const upgradedFlags = new Uint32Array(upgraded.kernelParams.buffer, upgraded.kernelParams.byteOffset + 32, 1)[0];
  assert.notEqual(upgradedFlags & KERNEL_FLAG_FLAT_CAMERA_BACKGROUND, 0);
  assert.equal(upgraded.environmentTexels.length, 4);
  assert.ok(Math.abs(upgraded.environmentTexels[0] - flatColor[0]) < 1e-6);
  assert.ok(Math.abs(upgraded.environmentTexels[1] - flatColor[1]) < 1e-6);
  assert.ok(Math.abs(upgraded.environmentTexels[2] - flatColor[2]) < 1e-6);
});

test('cameraBackground validates input types and ranges', () => {
  const camera = pinholeCamera({ eye: [0, 0, 3], target: [0, 0, 0], fieldOfViewDegrees: 60, width: 8, height: 8 });
  const scene = {
    environment: makeSolidEnvironment(2, 1, [1, 1, 1]),
    materials: [{ color: [0.8, 0.8, 0.8], roughness: 1 }],
    instances: [asInstance(panelGeometry(0.4, 0.4), placement({ translation: [0, 0, 0] }), 0)],
  };
  assert.throws(
    () => buildNativeInputV2(scene, camera, { width: 8, height: 8, samples: 1, cameraBackground: [1, -0.1, 0] }),
    RangeError,
  );
  assert.throws(
    () => buildNativeInputV2(scene, camera, { width: 8, height: 8, samples: 1, cameraBackground: 'bad' }),
    RangeError,
  );
});

test('cameraBackground shows flat colour on sky, sun and straight glass while HDRI and sun light geometry', { skip }, () => {
  const camera = pinholeCamera({ eye: [0, 0, 3], target: [0, 0, 0], fieldOfViewDegrees: 60, width: WIDTH, height: HEIGHT });
  const environment = makeSolidEnvironment(8, 4, [0.0, 0.9, 0.2], 2.0);
  const flatColor = [0.6, 0.15, 0.05];
  const traceOptions = { width: WIDTH, height: HEIGHT, samples: SAMPLES, seed: 11, filter: 'box' };

  const litScene = {
    environment,
    cameraBackground: flatColor,
    lights: {
      sun: {
        direction: [0, 0, 1],
        color: [20, 20, 20],
        angularRadius: 0.15,
        cameraVisible: true,
      },
      points: [],
      spots: [],
      areas: [],
    },
    materials: [{ color: [0.9, 0.9, 0.9], roughness: 1, doubleSided: true }],
    // Offset panel to the right so center (16,16) views straight along -Z into the cameraVisible sun disk.
    instances: [asInstance(panelGeometry(0.45, 0.45), placement({ translation: [1.0, 0, 0] }), 0)],
  };

  const rgba = traceNative(buildNativeInputV2(litScene, camera, traceOptions), {
    width: WIDTH,
    height: HEIGHT,
    samples: SAMPLES,
    kernel: 'cycles',
  }).rgba;

  const corner = readPixelRgb(rgba, WIDTH, 1, 1);
  assert.ok(Math.abs(corner[0] - flatColor[0]) < 0.02, `corner R expected ${flatColor[0]}, got ${corner[0]}`);
  assert.ok(Math.abs(corner[1] - flatColor[1]) < 0.02, `corner G expected ${flatColor[1]}, got ${corner[1]}`);
  assert.ok(Math.abs(corner[2] - flatColor[2]) < 0.02, `corner B expected ${flatColor[2]}, got ${corner[2]}`);

  const sunCenter = readPixelRgb(rgba, WIDTH, 16, 16);
  assert.ok(Math.abs(sunCenter[0] - flatColor[0]) < 0.02, `sun disk must hide behind flat background; got R=${sunCenter[0]}`);
  assert.ok(Math.abs(sunCenter[1] - flatColor[1]) < 0.02, `sun disk must hide behind flat background; got G=${sunCenter[1]}`);
  assert.ok(Math.abs(sunCenter[2] - flatColor[2]) < 0.02, `sun disk must hide behind flat background; got B=${sunCenter[2]}`);

  // Lit white panel on the right still receives HDRI + sun lighting.
  const panelPixel = readPixelRgb(rgba, WIDTH, 26, 16);
  assert.ok(panelPixel[1] > 0.5, `diffuse panel G should be lit by green HDRI + sun, got ${panelPixel[1]}`);

  // Smooth thin-walled glass sheet covering the view passes camera rays straight through to flatColor.
  const glassScene = {
    environment,
    cameraBackground: flatColor,
    lights: { sun: null, points: [], spots: [], areas: [] },
    materials: [{ color: [1, 1, 1], roughness: 0, metallic: 0, transmission: 1, ior: 1.0, thinWalled: true }],
    instances: [asInstance(panelGeometry(3, 3), placement({ translation: [0, 0, 1.5] }), 0)],
  };
  const glassRgba = traceNative(buildNativeInputV2(glassScene, camera, traceOptions), {
    width: WIDTH,
    height: HEIGHT,
    samples: SAMPLES,
    kernel: 'cycles',
  }).rgba;
  const throughGlass = readPixelRgb(glassRgba, WIDTH, 16, 16);
  assert.ok(Math.abs(throughGlass[0] - flatColor[0]) < 0.02, `through-glass R expected ${flatColor[0]}, got ${throughGlass[0]}`);
  assert.ok(Math.abs(throughGlass[1] - flatColor[1]) < 0.02, `through-glass G expected ${flatColor[1]}, got ${throughGlass[1]}`);
  assert.ok(Math.abs(throughGlass[2] - flatColor[2]) < 0.02, `through-glass B expected ${flatColor[2]}, got ${throughGlass[2]}`);
});
