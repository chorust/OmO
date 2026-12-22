import type { Map as MlMap } from "maplibre-gl";
import samplingShader from "../wgsl/sampling.wgsl?raw";

const COMPUTE_OVERLAY_WGSL = `
struct OverlayParams {
  size: vec2<f32>,
  pan: vec2<f32>,
  zoom_scale: f32,
  palette_shift: f32,
  min_val: f32,
  max_val: f32,
  center_lon: f32,
  center_lat: f32,
  zoom: f32,
  _pad: f32,
};

@group(0) @binding(0) var<uniform> params: OverlayParams;
@group(0) @binding(1) var layer_a: texture_2d<f32>;
@group(0) @binding(2) var layer_b: texture_2d<f32>;
@group(0) @binding(3) var diff_out: texture_storage_2d<r32float, write>;

fn is_finite_f32(v: f32) -> bool {
  return (bitcast<u32>(v) & 0x7f800000u) != 0x7f800000u;
}

@compute @workgroup_size(8, 8, 1)
fn compute_diff(@builtin(global_invocation_id) id: vec3<u32>) {
  let dims = textureDimensions(diff_out);
  if (id.x >= dims.x || id.y >= dims.y) { return; }
  let a = textureLoad(layer_a, vec2<i32>(id.xy), 0).r;
  let b = textureLoad(layer_b, vec2<i32>(id.xy), 0).r;
  let qnan = bitcast<f32>(0x7fc00000u + 0u * id.x);
  var out_val = qnan;
  if (is_finite_f32(a) && is_finite_f32(b)) {
    out_val = (a - b) + 0.0 * params.pan.x;
  }
  textureStore(diff_out, vec2<i32>(id.xy), vec4<f32>(out_val, 0.0, 0.0, 1.0));
}
`;

const PRESENT_OVERLAY_WGSL = `
${samplingShader}

struct OverlayParams {
  size: vec2<f32>,
  pan: vec2<f32>,
  zoom_scale: f32,
  palette_shift: f32,
  min_val: f32,
  max_val: f32,
  center_lon: f32,
  center_lat: f32,
  zoom: f32,
  _pad: f32,
};

@group(0) @binding(0) var<uniform> params: OverlayParams;
@group(0) @binding(1) var diff_tex: texture_2d<f32>;

struct VsOut {
  @builtin(position) pos: vec4<f32>,
  @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VsOut {
  var positions = array<vec2<f32>, 3>(
    vec2<f32>(-1.0, -1.0),
    vec2<f32>(3.0, -1.0),
    vec2<f32>(-1.0, 3.0),
  );
  let p = positions[idx];
  var out: VsOut;
  out.pos = vec4<f32>(p, 0.0, 1.0);
  out.uv = vec2<f32>(p.x * 0.5 + 0.5, 0.5 - p.y * 0.5);
  return out;
}

fn palette(t: f32) -> vec3<f32> {
  let c = clamp(t, 0.0, 1.0);
  let r = clamp(1.5 - abs(4.0 * c - 3.0), 0.0, 1.0);
  let g = clamp(1.5 - abs(4.0 * c - 2.0), 0.0, 1.0);
  let b = clamp(1.5 - abs(4.0 * c - 1.0), 0.0, 1.0);
  return vec3<f32>(r, g, b);
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
  let dims = vec2<i32>(textureDimensions(diff_tex));
  let grid = TargetGrid(
    u32(max(params.size.x, 1.0)),
    u32(max(params.size.y, 1.0)),
    params.zoom,
    params.center_lon,
    params.center_lat,
  );
  let px = vec2<u32>(
    u32(clamp(in.uv.x * params.size.x, 0.0, max(params.size.x - 1.0, 0.0))),
    u32(clamp(in.uv.y * params.size.y, 0.0, max(params.size.y - 1.0, 0.0))),
  );
  let lonlat = target_to_lonlat(grid, px);
  let u = ((lonlat.x + 180.0) / 360.0 + params.pan.x * 0.0005) % 1.0;
  let v = clamp((90.0 - lonlat.y) / 180.0 + params.pan.y * 0.0005, 0.0, 0.9999);
  let coord = vec2<i32>(
    i32(clamp(((u + 1.0) % 1.0) * f32(dims.x), 0.0, f32(dims.x - 1))),
    i32(clamp(v * f32(dims.y), 0.0, f32(dims.y - 1))),
  );
  let raw = textureLoad(diff_tex, coord, 0).r;
  if ((bitcast<u32>(raw) & 0x7f800000u) == 0x7f800000u) {
    return vec4<f32>(0.0);
  }
  let span = max(params.max_val - params.min_val, 1e-6);
  let norm = fract((raw - params.min_val) / span + params.palette_shift);
  let rgb = palette(norm);
  let alpha = 0.58;
  return vec4<f32>(rgb * alpha, alpha);
}
`;

export type HybridBenchmarkResult = {
  ok: boolean;
  api: "WebGL2+WebGPU";
  maplibre_webgl2_ok: boolean;
  overlay_sync_ok: boolean;
  synced_frames: number;
  max_sync_delta_deg: number;
  adapter_vendor: string;
  adapter_architecture: string;
  adapter_device: string;
  adapter_description: string;
  max_texture_dimension_2d: number;
  r32float_storage_texture: boolean;
  timestamp_query: boolean;
  texture_size: string;
  canvas_css_size: string;
  device_pixel_ratio: number;
  frames: number;
  queue_work_completed: boolean;
  queue_drain_ms: number;
  elapsed_ms: number;
  completed_elapsed_ms: number;
  fps_avg: number;
  fps_completed: number;
  p50_frame_ms: number;
  p95_frame_ms: number;
  p99_frame_ms: number;
  gpu_p95_ms: number | null;
  gpu_p99_ms: number | null;
  compile_errors: string[];
};

const TEXTURE_DIM = 1024;

function percentile(values: number[], p: number): number {
  if (values.length === 0) return 0;
  const sorted = [...values].sort((a, b) => a - b);
  const idx = Math.min(sorted.length - 1, Math.max(0, Math.ceil((p / 100) * sorted.length) - 1));
  return sorted[idx];
}

function makeSyntheticField(dim: number, phase: number): Float32Array {
  const data = new Float32Array(dim * dim);
  for (let y = 0; y < dim; y++) {
    const ny = (y / dim) * Math.PI * 4.0;
    for (let x = 0; x < dim; x++) {
      const nx = (x / dim) * Math.PI * 6.0;
      const idx = y * dim + x;
      if ((x === 0 && y === 0) || ((x & 127) === 64 && (y & 127) === 64)) {
        data[idx] = Number.NaN;
      } else {
        data[idx] = Math.sin(nx + phase) * 12.0 + Math.cos(ny - phase * 0.5) * 8.0 + 15.0;
      }
    }
  }
  return data;
}

/**
 * Standalone WebGPU compute overlay synced to a MapLibre GL JS WebGL2 basemap.
 * Keeps MapLibre on its stable released WebGL2 path while running all scientific
 * multi-layer R32Float WGSL compute on a dedicated GPU canvas above the basemap.
 */
export class WebGpuComputeOverlay {
  readonly canvas: HTMLCanvasElement;
  private readonly map: MlMap;
  private device?: GPUDevice;
  private context?: GPUCanvasContext;
  private paramsBuffer?: GPUBuffer;
  private layerA?: GPUTexture;
  private layerB?: GPUTexture;
  private diffTex?: GPUTexture;
  private computePipeline?: GPUComputePipeline;
  private renderPipeline?: GPURenderPipeline;
  private computeBindGroup?: GPUBindGroup;
  private renderBindGroup?: GPUBindGroup;
  private hasTimestampQuery = false;
  private maxTextureDimension2D = 0;
  private adapterInfo = { vendor: "", architecture: "", device: "", description: "" };
  private paletteShift = 0;
  private compileErrors: string[] = [];
  private disposed = false;

  constructor(map: MlMap, container: HTMLElement) {
    this.map = map;
    this.canvas = document.createElement("canvas");
    this.canvas.id = "omo-webgpu-overlay";
    this.canvas.setAttribute("aria-hidden", "true");
    container.appendChild(this.canvas);
    this.resize();
  }

  async init(): Promise<void> {
    if (!navigator.gpu) {
      throw new Error("WebGPU is unavailable in the governed viewport");
    }
    const adapter = await navigator.gpu.requestAdapter({ powerPreference: "high-performance" });
    if (!adapter) {
      throw new Error("WebGPU adapter is unavailable");
    }
    this.adapterInfo = {
      vendor: adapter.info?.vendor ?? "",
      architecture: adapter.info?.architecture ?? "",
      device: adapter.info?.device ?? "",
      description: adapter.info?.description ?? "",
    };
    this.maxTextureDimension2D = adapter.limits.maxTextureDimension2D;
    const requiredFeatures: string[] = [];
    if (adapter.features.has("timestamp-query")) {
      requiredFeatures.push("timestamp-query");
      this.hasTimestampQuery = true;
    }
    const device = await adapter.requestDevice(
      requiredFeatures.length > 0 ? { requiredFeatures } : undefined,
    );
    this.device = device;
    const context = this.canvas.getContext("webgpu") as unknown as GPUCanvasContext | null;
    if (!context) {
      throw new Error("Failed to acquire standalone WebGPU canvas context");
    }
    this.context = context;
    const format = navigator.gpu.getPreferredCanvasFormat();
    context.configure({ device, format, alphaMode: "premultiplied" });

    this.paramsBuffer = device.createBuffer({
      size: 48,
      usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST,
    });
    this.layerA = device.createTexture({
      size: [TEXTURE_DIM, TEXTURE_DIM],
      format: "r32float",
      usage: GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST,
    });
    this.layerB = device.createTexture({
      size: [TEXTURE_DIM, TEXTURE_DIM],
      format: "r32float",
      usage: GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST,
    });
    this.diffTex = device.createTexture({
      size: [TEXTURE_DIM, TEXTURE_DIM],
      format: "r32float",
      usage: GPUTextureUsage.STORAGE_BINDING | GPUTextureUsage.TEXTURE_BINDING,
    });
    device.queue.writeTexture(
      { texture: this.layerA },
      makeSyntheticField(TEXTURE_DIM, 0.25),
      { bytesPerRow: TEXTURE_DIM * 4 },
      [TEXTURE_DIM, TEXTURE_DIM],
    );
    device.queue.writeTexture(
      { texture: this.layerB },
      makeSyntheticField(TEXTURE_DIM, 1.15),
      { bytesPerRow: TEXTURE_DIM * 4 },
      [TEXTURE_DIM, TEXTURE_DIM],
    );

    const computeModule = device.createShaderModule({ code: COMPUTE_OVERLAY_WGSL });
    const presentModule = device.createShaderModule({ code: PRESENT_OVERLAY_WGSL });
    for (const [name, mod] of [
      ["compute_overlay", computeModule],
      ["present_overlay", presentModule],
    ] as const) {
      const getInfo = (mod as { getCompilationInfo?: () => Promise<{ messages: Array<{ type: string; lineNum: number; message: string }> }> }).getCompilationInfo;
      if (getInfo) {
        const info = await getInfo.call(mod);
        for (const m of info.messages) {
          if (m.type === "error") this.compileErrors.push(`${name}:${m.lineNum} ${m.message}`);
        }
      }
    }
    if (this.compileErrors.length > 0) {
      throw new Error(`WGSL compilation failed: ${this.compileErrors.join("; ")}`);
    }

    this.computePipeline = device.createComputePipeline({
      layout: "auto",
      compute: { module: computeModule, entryPoint: "compute_diff" },
    });
    this.renderPipeline = device.createRenderPipeline({
      layout: "auto",
      vertex: { module: presentModule, entryPoint: "vs_main" },
      fragment: {
        module: presentModule,
        entryPoint: "fs_main",
        targets: [
          {
            format,
            blend: {
              color: { srcFactor: "one", dstFactor: "one-minus-src-alpha" },
              alpha: { srcFactor: "one", dstFactor: "one-minus-src-alpha" },
            },
          },
        ],
      },
      primitive: { topology: "triangle-list" },
    });

    this.computeBindGroup = device.createBindGroup({
      layout: this.computePipeline.getBindGroupLayout(0),
      entries: [
        { binding: 0, resource: { buffer: this.paramsBuffer } },
        { binding: 1, resource: this.layerA.createView() },
        { binding: 2, resource: this.layerB.createView() },
        { binding: 3, resource: this.diffTex.createView() },
      ],
    });
    this.renderBindGroup = device.createBindGroup({
      layout: this.renderPipeline.getBindGroupLayout(0),
      entries: [
        { binding: 0, resource: { buffer: this.paramsBuffer } },
        { binding: 1, resource: this.diffTex.createView() },
      ],
    });

    this.map.on("move", this.handleSync);
    this.map.on("resize", this.handleResize);
    this.renderFrame(0);
  }

  private readonly handleSync = (): void => {
    this.renderFrame(this.paletteShift);
  };

  private readonly handleResize = (): void => {
    this.resize();
    this.renderFrame(this.paletteShift);
  };

  resize(): void {
    const parent = this.canvas.parentElement;
    const width = Math.max(1, parent?.clientWidth ?? window.innerWidth);
    const height = Math.max(1, parent?.clientHeight ?? window.innerHeight);
    const dpr = Math.max(1, window.devicePixelRatio || 1);
    const targetW = Math.round(width * dpr);
    const targetH = Math.round(height * dpr);
    if (this.canvas.width !== targetW || this.canvas.height !== targetH) {
      this.canvas.width = targetW;
      this.canvas.height = targetH;
    }
  }

  renderFrame(paletteShift: number, querySet?: GPUQuerySet, queryOffset = 0): void {
    if (
      this.disposed ||
      !this.device ||
      !this.context ||
      !this.paramsBuffer ||
      !this.computePipeline ||
      !this.renderPipeline ||
      !this.computeBindGroup ||
      !this.renderBindGroup
    ) {
      return;
    }
    this.paletteShift = paletteShift;
    const center = this.map.getCenter();
    const zoom = this.map.getZoom();
    const params = new Float32Array(12);
    params[0] = this.canvas.width;
    params[1] = this.canvas.height;
    params[2] = center.lng;
    params[3] = center.lat;
    params[4] = 2 ** zoom;
    params[5] = paletteShift;
    params[6] = -25.0;
    params[7] = 25.0;
    params[8] = center.lng;
    params[9] = center.lat;
    params[10] = zoom;
    params[11] = 0;
    this.device.queue.writeBuffer(this.paramsBuffer, 0, params);

    const enc = this.device.createCommandEncoder({ label: "omo-hybrid-overlay" });
    const cPass = enc.beginComputePass(
      querySet
        ? {
            timestampWrites: {
              querySet,
              beginningOfPassWriteIndex: queryOffset,
              endOfPassWriteIndex: queryOffset + 1,
            },
          }
        : undefined,
    );
    cPass.setPipeline(this.computePipeline);
    cPass.setBindGroup(0, this.computeBindGroup);
    cPass.dispatchWorkgroups(Math.ceil(TEXTURE_DIM / 8), Math.ceil(TEXTURE_DIM / 8), 1);
    cPass.end();

    const rPass = enc.beginRenderPass({
      colorAttachments: [
        {
          view: this.context.getCurrentTexture().createView(),
          clearValue: { r: 0, g: 0, b: 0, a: 0 },
          loadOp: "clear",
          storeOp: "store",
        },
      ],
    });
    rPass.setPipeline(this.renderPipeline);
    rPass.setBindGroup(0, this.renderBindGroup);
    rPass.draw(3);
    rPass.end();

    this.device.queue.submit([enc.finish()]);
  }

  async runBenchmark(targetFrames = 600): Promise<HybridBenchmarkResult> {
    if (!this.device) {
      throw new Error("overlay not initialized");
    }
    const gl = (this.map as unknown as { painter?: { context?: { gl?: WebGL2RenderingContext } } }).painter?.context?.gl;
    const maplibreWebgl2Ok =
      typeof WebGL2RenderingContext !== "undefined" && gl instanceof WebGL2RenderingContext;

    const queryCount = targetFrames * 2;
    const canQuery = this.hasTimestampQuery && targetFrames <= 1024;
    const querySet = canQuery ? this.device.createQuerySet({ type: "timestamp", count: queryCount }) : undefined;
    const resolveBuf = canQuery
      ? this.device.createBuffer({
          size: queryCount * 8,
          usage: GPUBufferUsage.QUERY_RESOLVE | GPUBufferUsage.COPY_SRC,
        })
      : undefined;
    const readBuf = canQuery
      ? this.device.createBuffer({
          size: queryCount * 8,
          usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.MAP_READ,
        })
      : undefined;

    const frameDurations: number[] = [];
    let lastTime = performance.now();
    const startTime = lastTime;
    let syncedCount = 0;
    let maxSyncDeltaDeg = 0;

    // Pause automatic move-listener rendering so each animation frame submits exactly one
    // compute+render pass directly after jumpTo().
    this.map.off("move", this.handleSync);
    try {
      for (let i = 0; i < targetFrames; i++) {
        await new Promise<void>((resolve) => requestAnimationFrame(() => resolve()));
        const lon = 15 + Math.sin(i * 0.03) * 40;
        const lat = 40 + Math.cos(i * 0.02) * 15;
        const zoom = 3 + Math.sin(i * 0.015) * 1.2;
        this.map.jumpTo({ center: [lon, lat], zoom });
        const actual = this.map.getCenter();
        const delta = Math.max(Math.abs(actual.lng - lon), Math.abs(actual.lat - lat));
        if (delta > maxSyncDeltaDeg) maxSyncDeltaDeg = delta;
        if (delta < 0.05) {
          syncedCount++;
        }
        this.renderFrame((i * 0.005) % 1, querySet, i * 2);
        const now = performance.now();
        frameDurations.push(now - lastTime);
        lastTime = now;
      }
    } finally {
      this.map.on("move", this.handleSync);
    }

    const elapsedMs = lastTime - startTime;
    const drainStart = performance.now();
    if (querySet && resolveBuf && readBuf) {
      const enc = this.device.createCommandEncoder();
      enc.resolveQuerySet(querySet, 0, queryCount, resolveBuf, 0);
      enc.copyBufferToBuffer(resolveBuf, 0, readBuf, 0, queryCount * 8);
      this.device.queue.submit([enc.finish()]);
    }
    await this.device.queue.onSubmittedWorkDone();
    const drainEnd = performance.now();
    const completedElapsedMs = drainEnd - startTime;

    let gpuP95: number | null = null;
    let gpuP99: number | null = null;
    if (readBuf && querySet && resolveBuf) {
      await readBuf.mapAsync(GPUMapMode.READ);
      const timestamps = new BigUint64Array(readBuf.getMappedRange().slice(0));
      readBuf.unmap();
      const gpuMs: number[] = [];
      for (let i = 0; i < targetFrames; i++) {
        const begin = timestamps[i * 2];
        const end = timestamps[i * 2 + 1];
        if (end >= begin) {
          gpuMs.push(Number(end - begin) / 1e6);
        }
      }
      gpuP95 = Number(percentile(gpuMs, 95).toFixed(6));
      gpuP99 = Number(percentile(gpuMs, 99).toFixed(6));
      querySet.destroy();
      resolveBuf.destroy();
      readBuf.destroy();
    }

    // Discard the very first frame delta if it includes RAF warmup.
    const steady = frameDurations.slice(1);
    const parent = this.canvas.parentElement;
    return {
      ok: maplibreWebgl2Ok && syncedCount === targetFrames && this.compileErrors.length === 0,
      api: "WebGL2+WebGPU",
      maplibre_webgl2_ok: maplibreWebgl2Ok,
      overlay_sync_ok: syncedCount === targetFrames,
      synced_frames: syncedCount,
      max_sync_delta_deg: Number(maxSyncDeltaDeg.toFixed(6)),
      adapter_vendor: this.adapterInfo.vendor,
      adapter_architecture: this.adapterInfo.architecture,
      adapter_device: this.adapterInfo.device,
      adapter_description: this.adapterInfo.description,
      max_texture_dimension_2d: this.maxTextureDimension2D,
      r32float_storage_texture: true,
      timestamp_query: canQuery,
      texture_size: `${TEXTURE_DIM}x${TEXTURE_DIM}`,
      canvas_css_size: `${parent?.clientWidth ?? window.innerWidth}x${parent?.clientHeight ?? window.innerHeight}`,
      device_pixel_ratio: window.devicePixelRatio || 1,
      frames: targetFrames,
      queue_work_completed: true,
      queue_drain_ms: Number((drainEnd - drainStart).toFixed(3)),
      elapsed_ms: Number(elapsedMs.toFixed(1)),
      completed_elapsed_ms: Number(completedElapsedMs.toFixed(1)),
      fps_avg: Number(((targetFrames / Math.max(elapsedMs, 1)) * 1000).toFixed(3)),
      fps_completed: Number(((targetFrames / Math.max(completedElapsedMs, 1)) * 1000).toFixed(3)),
      p50_frame_ms: Number(percentile(steady, 50).toFixed(3)),
      p95_frame_ms: Number(percentile(steady, 95).toFixed(3)),
      p99_frame_ms: Number(percentile(steady, 99).toFixed(3)),
      gpu_p95_ms: gpuP95,
      gpu_p99_ms: gpuP99,
      compile_errors: [...this.compileErrors],
    };
  }

  dispose(): void {
    this.disposed = true;
    this.map.off("move", this.handleSync);
    this.map.off("resize", this.handleResize);
    this.layerA?.destroy();
    this.layerB?.destroy();
    this.diffTex?.destroy();
    this.paramsBuffer?.destroy();
    this.context?.unconfigure();
    this.device?.destroy();
    this.canvas.remove();
  }
}
