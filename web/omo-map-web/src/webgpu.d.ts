interface GPUDevice {
  createShaderModule(descriptor: { code: string }): unknown;
  createComputePipeline(descriptor: { layout: string; compute: { module: unknown; entryPoint: string } }): GPUComputePipeline;
  createCommandEncoder(descriptor?: { label?: string }): GPUCommandEncoder;
  queue: { submit(commands: unknown[]): void };
}
interface GPUCommandEncoder {
  beginComputePass(): GPUComputePassEncoder;
  finish(): unknown;
}
interface GPUComputePassEncoder {
  setPipeline(pipeline: GPUComputePipeline): void;
  dispatchWorkgroups(x: number, y?: number, z?: number): void;
  end(): void;
}
interface GPUAdapter { requestDevice(): Promise<GPUDevice>; }
interface Navigator { gpu?: { requestAdapter(): Promise<GPUAdapter | null> }; }
interface GPUComputePipeline {}
