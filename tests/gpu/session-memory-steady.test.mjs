// Pins bounded process memory across synchronous session frames with a-trous denoise and post (#34).
import assert from 'node:assert/strict';
import { test } from 'node:test';

import { buildNativeInputV2, createNativeSession, findNativeAddon } from '../../index.mjs';
import { floorGeometry, placement } from '../../tools/dispersion-scenes.mjs';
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

const WIDTH = 640;
const HEIGHT = 360;
const SAMPLES = 1;
const FRAMES = 32;
const MEBIBYTE = 1024 * 1024;

test('synchronous session.render frames with denoise and post keep bounded RSS without event-loop yields (#34)', { skip }, () => {
  const camera = pinholeCamera({ eye: [0, 1.5, 3], target: [0, 0, 0], fieldOfViewDegrees: 45, width: WIDTH, height: HEIGHT });
  const floor = floorGeometry(10);
  const scene = {
    materials: [{ color: [0.8, 0.8, 0.8], roughness: 1 }],
    instances: [{
      geometry: {
        positions: Float32Array.from(floor.positions),
        normals: Float32Array.from(floor.normals),
        indices: Uint32Array.from(floor.indices),
      },
      matrix: placement({}),
      materialIndex: 0,
    }],
    lights: { sun: { direction: [0, 1, 0], color: [2, 2, 2] } },
  };
  const input = buildNativeInputV2(scene, camera, { width: WIDTH, height: HEIGHT, samples: SAMPLES, bounces: 2 });
  const session = createNativeSession(input, { kernel: 'cycles', width: WIDTH, height: HEIGHT, samples: SAMPLES });

  let baselineRss = 0;
  let lastResult = null;
  try {
    for (let frame = 0; frame < FRAMES; frame += 1) {
      const rendered = session.render({
        kernel: 'cycles',
        width: WIDTH,
        height: HEIGHT,
        samples: SAMPLES,
        denoise: 'atrous',
        post: {},
      });
      if (frame === 8) {
        baselineRss = process.memoryUsage().rss;
      }
      if (frame === FRAMES - 1) {
        lastResult = rendered;
      }
    }
    const finalRss = process.memoryUsage().rss;
    const growthMiB = (finalRss - baselineRss) / MEBIBYTE;
    assert.ok(lastResult.rgba instanceof Float32Array);
    assert.ok(lastResult.denoisedRgba instanceof Float32Array);
    assert.ok(lastResult.display instanceof Uint8Array);
    assert.equal(lastResult.rgba.length, WIDTH * HEIGHT * 4);
    assert.equal(lastResult.denoisedRgba.length, WIDTH * HEIGHT * 4);
    assert.equal(lastResult.display.length, WIDTH * HEIGHT * 4);
    // Without V8-owned outputs, 23 uncollected frames at 640x360 with denoise+post retain > 340 MiB here.
    assert.ok(growthMiB < 96, `expected bounded synchronous RSS growth (< 96 MiB), got ${growthMiB.toFixed(1)} MiB`);
  } finally {
    session.close();
  }
});
