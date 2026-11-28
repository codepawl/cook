// Weighting transmission by (1 - metallic) so metallic materials stay opaque even with transmission set (cook#69).
import assert from 'node:assert/strict';
import { test } from 'node:test';

import { findNativeAddon, traceNative } from '../../index.mjs';
import { buildNativeInputV2 } from '../../pack-input-v2.mjs';
import { panelGeometry, placement } from '../../tools/dispersion-scenes.mjs';
import { pinholeCamera } from '../../tools/make-fixture-pack.mjs';

function skipReason() {
  try {
    return findNativeAddon() === null ? 'the native addon is not built (run `node build.mjs`, needs Rust and a Vulkan adapter with ray queries)' : false;
  } catch (environmentError) {
    return environmentError.message;
  }
}
const skip = skipReason();

const WIDTH = 32;
const HEIGHT = 32;
const SAMPLES = 32;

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

function renderPanel(frontMaterial, { frontLights = true } = {}) {
  const camera = pinholeCamera({ eye: [0, 0, 2], target: [0, 0, 0], fieldOfViewDegrees: 45, width: WIDTH, height: HEIGHT });
  const scene = {
    materials: [
      { ...frontMaterial, doubleSided: true },
      { color: [1, 0.1, 0.1], roughness: 1, emissionColor: [6, 0, 0], emissionStrength: 1 },
    ],
    instances: [
      asInstance(panelGeometry(1, 1), placement({ translation: [0, 0, 0] }), 0),
      asInstance(panelGeometry(8, 8), placement({ translation: [0, 0, -1] }), 1),
    ],
    ...(frontLights ? { lights: { pointLights: [{ position: [0, 0.5, 2.5], color: [1, 1, 1], intensity: 8, radius: 0 }] } } : {}),
  };
  const options = { width: WIDTH, height: HEIGHT, samples: SAMPLES, seed: 7, bounces: 4, backgroundColor: [0, 0, 0] };
  return traceNative(buildNativeInputV2(scene, camera, options), { width: WIDTH, height: HEIGHT, samples: SAMPLES, kernel: 'cycles' }).rgba;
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

function sideRedMean(rgba, columnStart, columnEnd) {
  let red = 0;
  let count = 0;
  for (let row = 8; row < HEIGHT - 8; row += 1) {
    for (let column = columnStart; column < columnEnd; column += 1) {
      red += rgba[(row * WIDTH + column) * 4];
      count += 1;
    }
  }
  return red / count;
}

test('a metallic panel with transmission 1 matches the same metal with transmission 0', { skip }, () => {
  const opaqueMetal = renderPanel({ color: [0.3, 0.5, 0.8], roughness: 0.25, metallic: 1, transmission: 0 });
  const transmissiveMetal = renderPanel({ color: [0.3, 0.5, 0.8], roughness: 0.25, metallic: 1, transmission: 1 });
  const error = meanRmse(opaqueMetal, transmissiveMetal);
  assert.ok(error < 1e-4, `metallic panel should ignore transmission, got RMSE ${error}`);

  const thinOpaque = renderPanel({ color: [0.3, 0.5, 0.8], roughness: 0, metallic: 1, transmission: 0, thinWalled: true });
  const thinTransmissive = renderPanel({ color: [0.3, 0.5, 0.8], roughness: 0, metallic: 1, transmission: 1, thinWalled: true });
  const thinError = meanRmse(thinOpaque, thinTransmissive);
  assert.ok(thinError < 1e-4, `thin metallic panel should ignore transmission, got RMSE ${thinError}`);
});

test('a glass panel stays transmissive while metallicRoughnessMap masks transmission per texel', { skip }, () => {
  const glass = renderPanel({ color: [1, 1, 1], roughness: 0, metallic: 0, transmission: 1, ior: 1.0, thinWalled: true }, { frontLights: false });
  const glassRed = sideRedMean(glass, 4, WIDTH - 4);
  assert.ok(glassRed > 4.0, `clear glass should transmit the glowing red backdrop, got red=${glassRed}`);

  // Left half (cols 0..3): metallic 1 (B=255), right half (cols 4..7): metallic 0 (B=0); roughness 0 (G=0).
  const texels = [];
  for (let column = 0; column < 8; column += 1) {
    texels.push(255, 0, column < 4 ? 255 : 0, 255);
  }
  const metallicRoughnessMap = { width: 8, height: 1, data: new Uint8Array(texels) };
  const split = renderPanel(
    { color: [1, 1, 1], roughness: 0, metallic: 1, transmission: 1, ior: 1.0, thinWalled: true, metallicRoughnessMap },
    { frontLights: false }
  );
  const metalHalfRed = sideRedMean(split, 2, 10);
  const glassHalfRed = sideRedMean(split, 22, 30);
  assert.ok(glassHalfRed > 4.0, `non-metallic half should transmit red backdrop, got ${glassHalfRed}`);
  assert.ok(metalHalfRed < 0.05, `metallic half should stay opaque black against no front lights, got ${metalHalfRed}`);
});
