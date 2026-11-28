// Pins the equirectangular direction and rotation convention of `environmentTexels` and `env_rotation` (cook#65).
import assert from 'node:assert/strict';
import { test } from 'node:test';

import { buildNativeInputV2, findNativeAddon, traceNative } from '../../index.mjs';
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

function normalize(vector) {
  const length = Math.hypot(vector[0], vector[1], vector[2]);
  return [vector[0] / length, vector[1] / length, vector[2] / length];
}

// Matches Crucible `equirectangularGlsl` / `src/physical-sky.js` (`u = 0.5` is `-Z`, clockwise from above).
function makeEquirectSunMap({ sunDirection, rotation = 0, width = 256, height = 128, sunRadiance = 400, sky = [0.2, 0.35, 0.6] } = {}) {
  const sun = normalize(sunDirection);
  const data = new Float32Array(width * height * 3);
  for (let row = 0; row < height; row += 1) {
    const polar = ((row + 0.5) / height) * Math.PI;
    const sinPolar = Math.sin(polar);
    const cosPolar = Math.cos(polar);
    for (let column = 0; column < width; column += 1) {
      const azimuth = ((column + 0.5) / width - 0.5) * 2 * Math.PI;
      const direction = [sinPolar * Math.sin(azimuth), cosPolar, -sinPolar * Math.cos(azimuth)];
      const dot = direction[0] * sun[0] + direction[1] * sun[1] + direction[2] * sun[2];
      const disc = dot > Math.cos((4 * Math.PI) / 180) ? sunRadiance : 0;
      const offset = (row * width + column) * 3;
      data[offset] = sky[0] + disc;
      data[offset + 1] = sky[1] + disc;
      data[offset + 2] = sky[2] + disc;
    }
  }
  return { width, height, channels: 3, data, intensity: 1, rotation };
}

function centerPixelLuminance(rgba, width, height) {
  const index = (Math.floor(height / 2) * width + Math.floor(width / 2)) * 4;
  return 0.2126 * rgba[index] + 0.7152 * rgba[index + 1] + 0.0722 * rgba[index + 2];
}

function lookLuminance(scene, targetDirection, { width = 16, height = 16, samples = 4 } = {}) {
  const camera = pinholeCamera({ eye: [0, 0, 0], target: targetDirection, fieldOfViewDegrees: 10, width, height });
  const input = buildNativeInputV2(scene, camera, { width, height, samples });
  const result = traceNative(input, { width, height, samples, kernel: 'cycles', seed: 1 });
  return centerPixelLuminance(result.rgba, width, height);
}

const dummyTriangle = {
  geometry: {
    positions: new Float32Array([0, -100, 0, 0.05, -100, 0, 0, -100, 0.05]),
    normals: new Float32Array([0, 1, 0, 0, 1, 0, 0, 1, 0]),
    indices: new Uint32Array([0, 1, 2]),
  },
  matrix: [1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1],
  materialIndex: 0,
};

test('HDRI sun direction matches u = atan2(map_x, -map_z)/(2*pi) + 0.5 and env_rotation (cook#65)', { skip }, () => {
  const offAxis = normalize([-0.85, 0.06, -0.3]);
  const offAxisScene = {
    environment: makeEquirectSunMap({ sunDirection: offAxis, rotation: 0 }),
    materials: [{ color: [0.8, 0.8, 0.8], roughness: 1 }],
    instances: [dummyTriangle],
  };
  const atOffAxis = lookLuminance(offAxisScene, offAxis);
  const atMinusZ = lookLuminance(offAxisScene, [0, 0.06, -1]);
  assert.ok(atOffAxis > 200, `expected bright sun along sunDirection, got ${atOffAxis}`);
  assert.ok(atMinusZ < 2, `expected plain sky along -Z when sun is off-axis, got ${atMinusZ}`);

  const rotatedScene = {
    environment: makeEquirectSunMap({ sunDirection: normalize([0, 0.35, -1]), rotation: Math.PI / 3 }),
    materials: [{ color: [0.8, 0.8, 0.8], roughness: 1 }],
    instances: [dummyTriangle],
  };
  const expectedRotated = normalize([-Math.sin(Math.PI / 3), 0.35 / Math.cos(Math.PI / 12), -Math.cos(Math.PI / 3)]);
  const atRotatedTarget = lookLuminance(rotatedScene, expectedRotated);
  const atOldMinusZ = lookLuminance(rotatedScene, [0, 0.35, -1]);
  assert.ok(atRotatedTarget > 200, `expected rotated sun at -60 deg from -Z, got ${atRotatedTarget}`);
  assert.ok(atOldMinusZ < 2, `expected plain sky at -Z after rotation = pi/3, got ${atOldMinusZ}`);

  // Lighting check: a white horizontal strip at world Y=0 lit by off-axis sun at +X/+Y vs -X/+Y.
  const wallGeometry = {
    positions: new Float32Array([
      -1, -1, -1, 1, -1, -1, 1, 1, -1, -1, 1, -1,
    ]),
    normals: new Float32Array([0, 0, 1, 0, 0, 1, 0, 0, 1, 0, 0, 1]),
    indices: new Uint32Array([0, 1, 2, 0, 2, 3]),
  };
  const sunAtPlusZ = makeEquirectSunMap({ sunDirection: [0, 0.5, 1], rotation: 0, sunRadiance: 800, sky: [0.05, 0.05, 0.05] });
  const frontCam = pinholeCamera({ eye: [0, 0, 2], target: [0, 0, -1], fieldOfViewDegrees: 40, width: 16, height: 16 });
  const litFront = traceNative(
    buildNativeInputV2({
      environment: sunAtPlusZ,
      materials: [{ color: [0.8, 0.8, 0.8], roughness: 1 }],
      instances: [{ geometry: wallGeometry, matrix: dummyTriangle.matrix, materialIndex: 0 }],
    }, frontCam, { width: 16, height: 16, samples: 64 }),
    { width: 16, height: 16, samples: 64, kernel: 'cycles', seed: 2 },
  );
  const unlitSunAtMinusZ = makeEquirectSunMap({ sunDirection: [0, 0.5, -1], rotation: 0, sunRadiance: 800, sky: [0.05, 0.05, 0.05] });
  const litBack = traceNative(
    buildNativeInputV2({
      environment: unlitSunAtMinusZ,
      materials: [{ color: [0.8, 0.8, 0.8], roughness: 1 }],
      instances: [{ geometry: wallGeometry, matrix: dummyTriangle.matrix, materialIndex: 0 }],
    }, frontCam, { width: 16, height: 16, samples: 64 }),
    { width: 16, height: 16, samples: 64, kernel: 'cycles', seed: 2 },
  );
  const frontLum = centerPixelLuminance(litFront.rgba, 16, 16);
  const backLum = centerPixelLuminance(litBack.rgba, 16, 16);
  assert.ok(frontLum > backLum * 10, `NEE should light surface facing sun (+Z) much more than opposite (-Z): ${frontLum} vs ${backLum}`);
});
