import type { CustomLayerInterface, CustomRenderMethodInput, Map as MlMap } from "maplibre-gl";
import computeShader from "../wgsl/compute_graph.wgsl?raw";
import samplingShader from "../wgsl/sampling.wgsl?raw";

type Session = { base_url: string; token: string };
type ComputeLayerOptions = {
  session: Session;
  graph: { output_node: string; nodes: unknown[] };
  blockPaths: string[];
};

/**
 * First party MapLibre custom layer seam. It owns only verified LocalHttp block fetches and the
 * WebGPU compute pass; CEF credentials are supplied by the host message bridge and never embedded
 * in the graph or source metadata.
 */
export class ComputeGraphLayer implements CustomLayerInterface {
  readonly id = "omo-compute-graph";
  readonly type = "custom" as const;
  readonly renderingMode = "2d" as const;
  private readonly options: ComputeLayerOptions;
  private device?: GPUDevice;
  private pipeline?: GPUComputePipeline;
  private lastRevision = 0;

  constructor(options: ComputeLayerOptions) {
    this.options = options;
  }

  async onAdd(_map: MlMap, _gl: WebGLRenderingContext): Promise<void> {
    if (!navigator.gpu) throw new Error("WebGPU is unavailable in the governed viewport");
    const adapter = await navigator.gpu.requestAdapter();
    if (!adapter) throw new Error("WebGPU adapter is unavailable");
    this.device = await adapter.requestDevice();
    this.pipeline = this.device.createComputePipeline({
      layout: "auto",
      compute: { module: this.device.createShaderModule({ code: `${samplingShader}\n${computeShader}` }), entryPoint: "execute_binary_mask_colorize" },
    });
    if (this.options.blockPaths.length === 0 || this.options.graph.nodes.length === 0) {
      throw new Error("compute graph layer needs at least one block and node");
    }
  }

  render(_gl: WebGL2RenderingContext, _options: CustomRenderMethodInput): void {
    if (!this.device || !this.pipeline) return;
    const encoder = this.device.createCommandEncoder({ label: "omo-compute-graph" });
    const pass = encoder.beginComputePass();
    pass.setPipeline(this.pipeline);
    pass.dispatchWorkgroups(1, 1, 1);
    pass.end();
    this.device.queue.submit([encoder.finish()]);
    this.lastRevision++;
  }

  onRemove(): void {
    this.device = undefined;
    this.pipeline = undefined;
  }

  revision(): number { return this.lastRevision; }
}
