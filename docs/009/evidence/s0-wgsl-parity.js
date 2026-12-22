const out = document.querySelector("#out");

const HAS_NO_DATA = 1;
const HAS_NO_DATA_RGB = 2;
const REJECT_ISOLATED = 4;
const METRIC_CIE_LAB = 8;

function setResult(payload) {
  const json = JSON.stringify(payload);
  out.textContent = json;
  document.title = `S0_RESULT ${json}`;
}

function numOrNull(v) {
  return Number.isFinite(v) ? v : null;
}

function makeParamsBuffer(device, opts) {
  const buf = new ArrayBuffer(64);
  const u32 = new Uint32Array(buf);
  const f32 = new Float32Array(buf);
  u32[0] = opts.width;
  u32[1] = opts.height;
  u32[2] = opts.stopCount ?? 0;
  u32[3] = opts.flags ?? 0;
  f32[4] = opts.scale ?? 1.0;
  f32[5] = opts.offset ?? 0.0;
  f32[6] = opts.maxDist ?? 0.0;
  f32[7] = opts.noData ?? 0.0;
  const w = opts.weights ?? [0, 0, 0, 0];
  f32[8] = w[0]; f32[9] = w[1]; f32[10] = w[2]; f32[11] = w[3] ?? 0;
  const nd = opts.noDataRgb ?? [0, 0, 0, 0];
  u32[12] = nd[0]; u32[13] = nd[1]; u32[14] = nd[2]; u32[15] = nd[3] ?? 0;
  const gpuBuf = device.createBuffer({
    size: 64,
    usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST,
  });
  device.queue.writeBuffer(gpuBuf, 0, buf);
  return gpuBuf;
}

function makeStorageBuffer(device, typedArray, usage = GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_DST | GPUBufferUsage.COPY_SRC) {
  const size = Math.max(16, typedArray.byteLength);
  const buf = device.createBuffer({ size, usage });
  device.queue.writeBuffer(buf, 0, typedArray);
  return buf;
}

async function readFloatBuffer(device, buffer, count) {
  const byteLen = count * 4;
  const readBuf = device.createBuffer({
    size: Math.max(16, byteLen),
    usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.MAP_READ,
  });
  const enc = device.createCommandEncoder();
  enc.copyBufferToBuffer(buffer, 0, readBuf, 0, byteLen);
  device.queue.submit([enc.finish()]);
  await readBuf.mapAsync(GPUMapMode.READ);
  const copy = new Float32Array(readBuf.getMappedRange().slice(0, byteLen));
  readBuf.unmap();
  readBuf.destroy();
  return Array.from(copy);
}

async function checkCompilation(module, name) {
  const info = await module.getCompilationInfo();
  const errors = info.messages
    .filter((m) => m.type === "error")
    .map((m) => `${name}:${m.lineNum}:${m.linePos} ${m.message}`);
  return errors;
}

async function dispatchDecoder(device, module, entryPoint, params, texture, stopsData, decodedInData, count, width, height) {
  const paramsBuf = makeParamsBuffer(device, params);
  const stopsBuf = makeStorageBuffer(device, stopsData);
  const decodedBuf = device.createBuffer({
    size: Math.max(16, count * 4),
    usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_SRC,
  });
  const decodedInBuf = makeStorageBuffer(device, decodedInData);
  const filteredBuf = device.createBuffer({
    size: Math.max(16, count * 4),
    usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_SRC,
  });

  const allEntries = [
    [0, { buffer: paramsBuf }],
    [1, texture.createView()],
    [2, { buffer: stopsBuf }],
    [3, { buffer: decodedBuf }],
    [4, { buffer: decodedInBuf }],
    [5, { buffer: filteredBuf }],
  ];
  const explicitLayout = device.createBindGroupLayout({
    entries: [
      { binding: 0, visibility: GPUShaderStage.COMPUTE, buffer: { type: "uniform" } },
      { binding: 1, visibility: GPUShaderStage.COMPUTE, texture: { sampleType: "unfilterable-float" } },
      { binding: 2, visibility: GPUShaderStage.COMPUTE, buffer: { type: "read-only-storage" } },
      { binding: 3, visibility: GPUShaderStage.COMPUTE, buffer: { type: "storage" } },
      { binding: 4, visibility: GPUShaderStage.COMPUTE, buffer: { type: "read-only-storage" } },
      { binding: 5, visibility: GPUShaderStage.COMPUTE, buffer: { type: "storage" } },
    ],
  });
  const explicitPipeline = device.createComputePipeline({
    layout: device.createPipelineLayout({ bindGroupLayouts: [explicitLayout] }),
    compute: { module, entryPoint },
  });
  const bindGroup = device.createBindGroup({
    layout: explicitLayout,
    entries: allEntries.map(([binding, resource]) => ({ binding, resource })),
  });
  const enc = device.createCommandEncoder();
  const pass = enc.beginComputePass();
  pass.setPipeline(explicitPipeline);
  pass.setBindGroup(0, bindGroup);
  pass.dispatchWorkgroups(Math.ceil(width / 8), Math.ceil(height / 8), 1);
  pass.end();
  device.queue.submit([enc.finish()]);
  const outBuf = entryPoint === "reject_isolated_palette_pixels" ? filteredBuf : decodedBuf;
  const result = await readFloatBuffer(device, outBuf, count);
  paramsBuf.destroy();
  stopsBuf.destroy();
  decodedBuf.destroy();
  decodedInBuf.destroy();
  filteredBuf.destroy();
  return result;
}

async function run() {
  if (!navigator.gpu) {
    setResult({ ok: false, error: "navigator.gpu unavailable" });
    return;
  }
  const adapter = await navigator.gpu.requestAdapter();
  if (!adapter) {
    setResult({ ok: false, error: "WebGPU adapter unavailable" });
    return;
  }
  const device = await adapter.requestDevice();
  const [decodersSrc, samplingSrc, graphSrc] = await Promise.all([
    fetch("omo-app://bundle/wgsl/decoders.wgsl").then((r) => r.text()),
    fetch("omo-app://bundle/wgsl/sampling.wgsl").then((r) => r.text()),
    fetch("omo-app://bundle/wgsl/compute_graph.wgsl").then((r) => r.text()),
  ]);

  const decoderModule = device.createShaderModule({ code: decodersSrc });
  const graphModule = device.createShaderModule({ code: `${samplingSrc}\n${graphSrc}` });
  const compileErrors = [
    ...(await checkCompilation(decoderModule, "decoders.wgsl")),
    ...(await checkCompilation(graphModule, "sampling+compute_graph.wgsl")),
  ];
  if (compileErrors.length > 0) {
    setResult({ ok: false, api: "WebGPU", adapter_vendor: adapter.info?.vendor ?? "", compile_errors: compileErrors });
    return;
  }

  // 1. IdentityFloat: [0.0, 1.5, -2.0, -999.0 (no_data), NaN, +Inf]
  const idValues = new Float32Array([0.0, 1.5, -2.0, -999.0, NaN, Infinity]);
  const idTex = device.createTexture({
    size: [6, 1],
    format: "r32float",
    usage: GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST,
  });
  device.queue.writeTexture({ texture: idTex }, idValues, { bytesPerRow: 24 }, { width: 6, height: 1 });
  const identityRaw = await dispatchDecoder(
    device, decoderModule, "decode_identity",
    { width: 6, height: 1, flags: HAS_NO_DATA, scale: 2.0, offset: -1.0, noData: -999.0 },
    idTex, new Float32Array(4), new Float32Array(6), 6, 6, 1,
  );
  idTex.destroy();

  // 2. LinearRgb: [[1,2,3,255], [10,20,30,255], [4,5,6,0]]
  const linBytes = new Uint8Array([1, 2, 3, 255, 10, 20, 30, 255, 4, 5, 6, 0]);
  const linTex = device.createTexture({
    size: [3, 1],
    format: "rgba8unorm",
    usage: GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST,
  });
  device.queue.writeTexture({ texture: linTex }, linBytes, { bytesPerRow: 12 }, { width: 3, height: 1 });
  const linearRaw = await dispatchDecoder(
    device, decoderModule, "decode_linear_rgb",
    { width: 3, height: 1, flags: HAS_NO_DATA_RGB, weights: [0.1, 0.01, 0.001, 0.0], offset: 0.25, noDataRgb: [10, 20, 30, 0] },
    linTex, new Float32Array(4), new Float32Array(3), 3, 3, 1,
  );
  linTex.destroy();

  // 3. PaletteLut (RgbEuclidean): red, blue, mid-purple, alpha-zero
  const stops = new Float32Array([255, 0, 0, 10.0, 0, 0, 255, 90.0]);
  const palBytes = new Uint8Array([255, 0, 0, 255, 0, 0, 255, 255, 128, 0, 128, 255, 255, 0, 0, 0]);
  const palTex = device.createTexture({
    size: [4, 1],
    format: "rgba8unorm",
    usage: GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST,
  });
  device.queue.writeTexture({ texture: palTex }, palBytes, { bytesPerRow: 16 }, { width: 4, height: 1 });
  const paletteRaw = await dispatchDecoder(
    device, decoderModule, "decode_palette",
    { width: 4, height: 1, stopCount: 2, flags: 0, maxDist: 8.0 },
    palTex, stops, new Float32Array(4), 4, 4, 1,
  );
  palTex.destroy();

  // 4. PaletteLut (CieLab D65): red should decode near 10.0, off-palette green rejected (NaN)
  const labBytes = new Uint8Array([255, 0, 0, 255, 0, 255, 0, 255, 128, 64, 32, 255]);
  const labTex = device.createTexture({
    size: [3, 1],
    format: "rgba8unorm",
    usage: GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST,
  });
  device.queue.writeTexture({ texture: labTex }, labBytes, { bytesPerRow: 12 }, { width: 3, height: 1 });
  const labRaw = await dispatchDecoder(
    device, decoderModule, "decode_palette",
    { width: 3, height: 1, stopCount: 2, flags: METRIC_CIE_LAB, maxDist: 1.0 },
    labTex, stops, new Float32Array(3), 3, 3, 1,
  );
  labTex.destroy();

  // 5. reject_isolated_palette_pixels: single finite pixel surrounded by NaN is masked
  const isoIn = new Float32Array([NaN, NaN, NaN, NaN, 42.0, NaN, NaN, NaN, NaN]);
  const dummyTex = device.createTexture({
    size: [3, 3],
    format: "rgba8unorm",
    usage: GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST,
  });
  const isoRaw = await dispatchDecoder(
    device, decoderModule, "reject_isolated_palette_pixels",
    { width: 3, height: 3, flags: REJECT_ISOLATED },
    dummyTex, new Float32Array(4), isoIn, 9, 3, 3,
  );
  dummyTex.destroy();

  // 6. ComputeGraph (sampling.wgsl + compute_graph.wgsl): Sub + Mask Gt 0 + Colorize
  const gLayout = device.createBindGroupLayout({
    entries: [
      { binding: 0, visibility: GPUShaderStage.COMPUTE, buffer: { type: "uniform" } },
      { binding: 1, visibility: GPUShaderStage.COMPUTE, buffer: { type: "read-only-storage" } },
      { binding: 2, visibility: GPUShaderStage.COMPUTE, buffer: { type: "read-only-storage" } },
      { binding: 3, visibility: GPUShaderStage.COMPUTE, buffer: { type: "storage" } },
      { binding: 4, visibility: GPUShaderStage.COMPUTE, buffer: { type: "storage" } },
    ],
  });
  const emptyLayout = device.createBindGroupLayout({ entries: [] });
  const gPipeline = device.createComputePipeline({
    layout: device.createPipelineLayout({ bindGroupLayouts: [emptyLayout, gLayout] }),
    compute: { module: graphModule, entryPoint: "execute_binary_mask_colorize" },
  });
  const gParamsBuf = device.createBuffer({ size: 32, usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST });
  const gParamsRaw = new ArrayBuffer(32);
  new Uint32Array(gParamsRaw, 0, 2).set([4, 1]);
  new Float32Array(gParamsRaw, 8, 2).set([0.0, 10.0]);
  new Uint32Array(gParamsRaw, 16, 2).set([1, 0]); // Sub, Gt
  new Float32Array(gParamsRaw, 24, 2).set([0.0, 0.0]); // threshold = 0.0
  device.queue.writeBuffer(gParamsBuf, 0, gParamsRaw);
  const lhsBuf = makeStorageBuffer(device, new Float32Array([10.0, 2.0, NaN, 5.0]));
  const rhsBuf = makeStorageBuffer(device, new Float32Array([3.0, 4.0, 1.0, 5.0]));
  const outBuf = device.createBuffer({ size: 16, usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_SRC });
  const colorBuf = device.createBuffer({ size: 64, usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_SRC });
  const enc = device.createCommandEncoder();
  const pass = enc.beginComputePass();
  pass.setPipeline(gPipeline);
  pass.setBindGroup(0, device.createBindGroup({ layout: emptyLayout, entries: [] }));
  pass.setBindGroup(1, device.createBindGroup({
    layout: gLayout,
    entries: [
      { binding: 0, resource: { buffer: gParamsBuf } },
      { binding: 1, resource: { buffer: lhsBuf } },
      { binding: 2, resource: { buffer: rhsBuf } },
      { binding: 3, resource: { buffer: outBuf } },
      { binding: 4, resource: { buffer: colorBuf } },
    ],
  }));
  pass.dispatchWorkgroups(1, 1, 1);
  pass.end();
  device.queue.submit([enc.finish()]);
  const gOut = await readFloatBuffer(device, outBuf, 4);
  const gColor = await readFloatBuffer(device, colorBuf, 16);
  const computeGraphOk =
    Math.abs(gOut[0] - 7.0) <= 1e-6 &&
    Number.isNaN(gOut[1]) &&
    Number.isNaN(gOut[2]) &&
    Number.isNaN(gOut[3]) &&
    gColor[3] === 1.0 &&
    gColor[7] === 0.0 &&
    gColor[11] === 0.0 &&
    gColor[15] === 0.0;

  const result = {
    ok: compileErrors.length === 0 && computeGraphOk && Number.isNaN(isoRaw[4]) && Number.isNaN(labRaw[1]) && Math.abs(labRaw[0] - 10.0) <= 1e-3 && Number.isNaN(identityRaw[3]) && Number.isNaN(identityRaw[4]) && Number.isNaN(identityRaw[5]) && Math.abs(paletteRaw[2] - 50.0) <= 1e-3 && Number.isNaN(paletteRaw[3]),
    api: "WebGPU",
    adapter_vendor: adapter.info?.vendor ?? "",
    compile_errors: compileErrors,
    // Exact keys expected by scripts/verify-009-decoders.py --compare
    identity: identityRaw.slice(0, 3).map(numOrNull),
    identity_nan_masks: identityRaw.slice(3, 6).map((v) => Number.isNaN(v)),
    linear_rgb: linearRaw.map(numOrNull),
    palette_lut: paletteRaw.slice(0, 2).map(numOrNull),
    palette_mid_purple: numOrNull(paletteRaw[2]),
    palette_alpha_zero_nan: Number.isNaN(paletteRaw[3]),
    palette_cie_lab: labRaw.map(numOrNull),
    isolated_center_masked: Number.isNaN(isoRaw[4]),
    compute_graph_output: gOut.map(numOrNull),
    compute_graph_ok: computeGraphOk,
  };
  setResult(result);
}

run().catch((err) => {
  setResult({ ok: false, error: String(err?.stack ?? err) });
});
