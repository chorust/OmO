// Minimal WebGPU type declarations for strict offline TypeScript compilation without external @webgpu/types.
interface GPUObjectBase {
  label?: string;
}
interface GPUAdapterInfo {
  vendor: string;
  architecture: string;
  device: string;
  description: string;
}
interface GPUSupportedFeatures {
  has(name: string): boolean;
}
interface GPUSupportedLimits {
  maxTextureDimension2D: number;
}
interface GPUAdapter {
  readonly info?: GPUAdapterInfo;
  readonly features: GPUSupportedFeatures;
  readonly limits: GPUSupportedLimits;
  requestDevice(descriptor?: { requiredFeatures?: string[] }): Promise<GPUDevice>;
}
interface GPUQueue {
  submit(commands: unknown[]): void;
  writeBuffer(buffer: GPUBuffer, bufferOffset: number, data: ArrayBufferView | ArrayBuffer, dataOffset?: number, size?: number): void;
  writeTexture(
    destination: { texture: GPUTexture },
    data: ArrayBufferView,
    dataLayout: { bytesPerRow: number; rowsPerImage?: number },
    size: { width: number; height: number; depthOrArrayLayers?: number } | [number, number],
  ): void;
  onSubmittedWorkDone(): Promise<void>;
}
interface GPUBuffer extends GPUObjectBase {
  mapAsync(mode: number, offset?: number, size?: number): Promise<void>;
  getMappedRange(offset?: number, size?: number): ArrayBuffer;
  unmap(): void;
  destroy(): void;
}
interface GPUTexture extends GPUObjectBase {
  createView(descriptor?: { format?: string }): GPUTextureView;
  destroy(): void;
}
interface GPUTextureView {}
interface GPUQuerySet {
  destroy(): void;
}
interface GPUCanvasContext {
  configure(configuration: { device: GPUDevice; format: string; alphaMode?: string }): void;
  getCurrentTexture(): GPUTexture;
  unconfigure(): void;
}
interface GPUShaderModule {}
interface GPUComputePipeline {
  getBindGroupLayout(index: number): unknown;
}
interface GPURenderPipeline {
  getBindGroupLayout(index: number): unknown;
}
interface GPUBindGroup {}
interface GPUComputePassEncoder {
  setPipeline(pipeline: GPUComputePipeline): void;
  setBindGroup(index: number, bindGroup: GPUBindGroup): void;
  dispatchWorkgroups(x: number, y?: number, z?: number): void;
  end(): void;
}
interface GPURenderPassEncoder {
  setPipeline(pipeline: GPURenderPipeline): void;
  setBindGroup(index: number, bindGroup: GPUBindGroup): void;
  draw(vertexCount: number, instanceCount?: number, firstVertex?: number, firstInstance?: number): void;
  end(): void;
}
interface GPUCommandEncoder {
  beginComputePass(descriptor?: {
    timestampWrites?: {
      querySet: GPUQuerySet;
      beginningOfPassWriteIndex?: number;
      endOfPassWriteIndex?: number;
    };
  }): GPUComputePassEncoder;
  beginRenderPass(descriptor: {
    colorAttachments: Array<{
      view: GPUTextureView;
      clearValue?: { r: number; g: number; b: number; a: number };
      loadOp: "clear" | "load";
      storeOp: "store" | "discard";
    }>;
  }): GPURenderPassEncoder;
  resolveQuerySet(querySet: GPUQuerySet, firstQuery: number, queryCount: number, destination: GPUBuffer, destinationOffset: number): void;
  copyBufferToBuffer(source: GPUBuffer, sourceOffset: number, destination: GPUBuffer, destinationOffset: number, size: number): void;
  finish(): unknown;
}
interface GPUDevice {
  readonly features: GPUSupportedFeatures;
  readonly queue: GPUQueue;
  createShaderModule(descriptor: { code: string }): GPUShaderModule;
  createComputePipeline(descriptor: { layout: string; compute: { module: GPUShaderModule; entryPoint: string } }): GPUComputePipeline;
  createRenderPipeline(descriptor: {
    layout: string;
    vertex: { module: GPUShaderModule; entryPoint: string };
    fragment: {
      module: GPUShaderModule;
      entryPoint: string;
      targets: Array<{
        format: string;
        blend?: {
          color: { srcFactor: string; dstFactor: string; operation?: string };
          alpha: { srcFactor: string; dstFactor: string; operation?: string };
        };
      }>;
    };
    primitive?: { topology?: string };
  }): GPURenderPipeline;
  createBuffer(descriptor: { size: number; usage: number }): GPUBuffer;
  createTexture(descriptor: {
    size: [number, number] | { width: number; height: number };
    format: string;
    usage: number;
  }): GPUTexture;
  createQuerySet(descriptor: { type: "timestamp"; count: number }): GPUQuerySet;
  createBindGroup(descriptor: {
    layout: unknown;
    entries: Array<{ binding: number; resource: unknown }>;
  }): GPUBindGroup;
  createCommandEncoder(descriptor?: { label?: string }): GPUCommandEncoder;
  destroy(): void;
}
interface NavigatorGPU {
  requestAdapter(options?: { powerPreference?: string }): Promise<GPUAdapter | null>;
  getPreferredCanvasFormat(): string;
}
interface Navigator {
  gpu?: NavigatorGPU;
}
declare const GPUBufferUsage: {
  MAP_READ: number;
  COPY_SRC: number;
  COPY_DST: number;
  UNIFORM: number;
  STORAGE: number;
  QUERY_RESOLVE: number;
};
declare const GPUTextureUsage: {
  COPY_DST: number;
  TEXTURE_BINDING: number;
  STORAGE_BINDING: number;
  RENDER_ATTACHMENT: number;
};
declare const GPUMapMode: { READ: number };
