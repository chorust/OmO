import * as maplibregl from "maplibre-gl";
import type { Map as MlMap } from "maplibre-gl";
import maplibreWorkerUrl from "maplibre-gl/dist/maplibre-gl-worker.mjs?url";
import decoderShader from "./wgsl/decoders.wgsl?raw";
import { ComputeGraphLayer, WebGpuComputeOverlay } from "./layers";
import "maplibre-gl/dist/maplibre-gl.css";
import "./style.css";

maplibregl.setWorkerUrl(maplibreWorkerUrl);

type Session = { base_url: string; token: string };
type BlockRef = {
  block_id: string;
  source_id: string;
  content_sha256: string;
  pixel_format: string;
  transport: { kind: "arena_slice" | "local_http"; path?: string; byte_len: number };
};
type HostMessage =
  | { type: "omo.map.session"; session: Session }
  | { type: "omo.map.compute"; graph: unknown }
  | { type: "omo.map.snapshot"; revision: number; blocks: BlockRef[]; compute_graph?: unknown; provenance?: string }
  | { type: "omo.map.clear" };

const status = document.querySelector<HTMLElement>("#status")!;
let session: Session | undefined;
let map: MlMap | undefined;
let computeGraph: { output_node: string; nodes: unknown[] } | undefined;
let computeLayer: ComputeGraphLayer | undefined;
let webgpuOverlay: WebGpuComputeOverlay | undefined;
let revision = 0;

const localStyle: maplibregl.StyleSpecification = {
  version: 8,
  sources: {},
  layers: [{ id: "background", type: "background", paint: { "background-color": "#101820" } }],
};

function validSession(value: Session): boolean {
  try {
    const url = new URL(value.base_url);
    return url.protocol === "http:" && url.hostname === "127.0.0.1" && Number(url.port) > 0 &&
      value.token.length === 64 && /^[0-9a-f]+$/i.test(value.token);
  } catch {
    return false;
  }
}

function ensureMap(): MlMap {
  if (map) return map;
  const createdMap = new maplibregl.Map({
    container: "map",
    style: localStyle,
    center: [15, 48],
    zoom: 3,
    attributionControl: false,
    hash: false,
    refreshExpiredTiles: false,
  });
  createdMap.on("error", (event) => {
    status.textContent = `Map error: ${event.error?.message ?? "unknown error"}`;
  });
  map = createdMap;
  return createdMap;
}

async function fetchBlock(block: BlockRef, expectedRevision: number): Promise<ArrayBuffer> {
  if (!session) throw new Error("map session is unavailable");
  const transport = block.transport;
  if (transport.kind !== "local_http" || !transport.path?.startsWith("/v1/blocks/")) {
    throw new Error(`block ${block.block_id} has no LocalHttp transport`);
  }
  const response = await fetch(new URL(transport.path, session.base_url), {
    headers: { Authorization: `Bearer ${session.token}` },
    cache: "no-store",
    credentials: "omit",
    redirect: "error",
  });
  if (!response.ok) throw new Error(`block request failed (${response.status})`);
  const bytes = await response.arrayBuffer();
  if (bytes.byteLength !== transport.byte_len) throw new Error("block byte length mismatch");
  if (expectedRevision !== revision) throw new DOMException("superseded snapshot", "AbortError");
  return bytes;
}

async function acceptSnapshot(message: Extract<HostMessage, { type: "omo.map.snapshot" }>): Promise<void> {
  if (message.revision < revision) return;
  revision = message.revision;
  const currentMap = ensureMap();
  const buffers = await Promise.all(message.blocks.map(async (block) => ({
    block,
    bytes: await fetchBlock(block, message.revision),
  })));
  if (message.revision !== revision) return;
  if (computeLayer && currentMap.getLayer(computeLayer.id)) currentMap.removeLayer(computeLayer.id);
  computeLayer = undefined;
  if (computeGraph && session) {
    computeLayer = new ComputeGraphLayer({
      session,
      graph: computeGraph,
      blockPaths: buffers.map(({ block }) => block.transport.path ?? ""),
    });
    currentMap.addLayer(computeLayer);
  }
  status.textContent = `${buffers.length} numeric block(s) received · ${message.provenance ?? "provenance pending"}`;
  // The WebGPU renderer consumes these verified buffers. MapLibre remains the pinned navigation
  // and projection surface; scalar data is never coerced into an image tile by this bridge.
  window.dispatchEvent(new CustomEvent("omo-map-snapshot-ready", {
    detail: {
      revision,
      blocks: buffers,
      graph: message.compute_graph ?? computeGraph,
      decoderShader,
    },
  }));
}

function onHostMessage(event: MessageEvent<HostMessage>): void {
  if (event.source !== window || event.origin !== window.location.origin || !event.data) return;
  const message = event.data;
  switch (message.type) {
    case "omo.map.session":
      if (!validSession(message.session)) {
        status.textContent = "Rejected invalid local map session";
        return;
      }
      session = message.session;
      ensureMap();
      status.textContent = "Local map session connected";
      break;
    case "omo.map.compute":
      computeGraph = message.graph as { output_node: string; nodes: unknown[] };
      window.dispatchEvent(new CustomEvent("omo-map-compute-graph", { detail: computeGraph }));
      break;
    case "omo.map.snapshot":
      void acceptSnapshot(message).catch((error: unknown) => {
        if (error instanceof DOMException && error.name === "AbortError") return;
        status.textContent = error instanceof Error ? error.message : "Unable to load map blocks";
      });
      break;
    case "omo.map.clear":
      revision++;
      session = undefined;
      computeGraph = undefined;
      computeLayer = undefined;
      status.textContent = "Map session cleared";
      window.dispatchEvent(new CustomEvent("omo-map-clear"));
      break;
  }
}

window.addEventListener("message", onHostMessage);
window.addEventListener("pagehide", () => {
  window.removeEventListener("message", onHostMessage);
  webgpuOverlay?.dispose();
  webgpuOverlay = undefined;
  map?.remove();
  map = undefined;
});

async function runHybridSpike(): Promise<void> {
  document.body.classList.add("s0-hybrid-bench");
  const currentMap = ensureMap();
  currentMap.resize();
  const container = document.querySelector<HTMLElement>("#map")!;
  await new Promise<void>((resolve) => {
    if (currentMap.loaded()) resolve();
    else currentMap.once("load", () => resolve());
  });
  const overlay = new WebGpuComputeOverlay(currentMap, container);
  webgpuOverlay = overlay;
  await overlay.init();
  const result = await overlay.runBenchmark(600);
  status.textContent = result.ok
    ? `Hybrid WebGL2+WebGPU OK · ${result.fps_avg} fps · p95 ${result.p95_frame_ms} ms`
    : "Hybrid WebGL2+WebGPU FAILED";
  document.title = `S0_RESULT ${JSON.stringify(result)}`;
}

if (document.querySelector('meta[name="omo-s0-hybrid"][content="1"]')) {
  void runHybridSpike().catch((error: unknown) => {
    const payload = { ok: false, api: "WebGL2+WebGPU", error: String(error) };
    status.textContent = error instanceof Error ? error.message : "Hybrid spike failed";
    document.title = `S0_RESULT ${JSON.stringify(payload)}`;
  });
}

window.parent.postMessage({ type: "omo.map.ready", protocol: 1 }, window.location.origin);
