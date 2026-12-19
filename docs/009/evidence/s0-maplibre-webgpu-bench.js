import { Map, setWorkerUrl } from 'omo-app://bundle/maplibre-gl-dev.mjs';

setWorkerUrl('omo-app://bundle/maplibre-gl-worker-dev.mjs');

const status = document.querySelector('#status');
const report = result => {
  const json = JSON.stringify(result);
  status.textContent = json;
  document.title = `S0_RESULT ${json}`;
  console.log(`S0_RESULT ${json}`);
};

const features = [];
for (let row = 0; row < 12; row++) {
  for (let column = 0; column < 20; column++) {
    const x = -120 + column * 12;
    const y = -60 + row * 10;
    features.push({
      type: 'Feature',
      properties: { index: row * 20 + column },
      geometry: {
        type: 'Polygon',
        coordinates: [[[x, y], [x + 9, y], [x + 9, y + 7], [x, y + 7], [x, y]]],
      },
    });
  }
}

const errors = [];
window.addEventListener('error', event => {
  console.error('WINDOW_ERROR ' + (event.error?.stack ?? event.message));
});
window.addEventListener('unhandledrejection', event => {
  console.error('UNHANDLED_REJECTION ' + (event.reason?.stack ?? event.reason));
});
const adapter = await navigator.gpu?.requestAdapter({ powerPreference: 'high-performance' });
if (!adapter) {
  report({ ok: false, error: 'WebGPU adapter unavailable' });
} else {
  const info = adapter.info ?? (adapter.requestAdapterInfo ? await adapter.requestAdapterInfo() : {});
  const adapterSummary = {
    vendor: info.vendor ?? '',
    architecture: info.architecture ?? '',
    device: info.device ?? '',
    description: info.description ?? '',
    maxTextureDimension2D: adapter.limits.maxTextureDimension2D,
  };
  const map = new Map({
    container: 'map',
    style: {
      version: 8,
      sources: {
        areas: {
          type: 'geojson',
          data: { type: 'FeatureCollection', features },
        },
      },
      layers: [
        { id: 'background', type: 'background', paint: { 'background-color': '#142334' } },
        { id: 'areas', type: 'fill', source: 'areas', paint: { 'fill-color': '#2b9d87', 'fill-opacity': 0.72 } },
        { id: 'outline', type: 'line', source: 'areas', paint: { 'line-color': '#d9efbc', 'line-width': 1 } },
      ],
    },
    center: [0, 0],
    zoom: 2.2,
    interactive: false,
    attributionControl: false,
    canvasContextAttributes: {
      contextType: 'webgpu',
      powerPreference: 'high-performance',
      alpha: true,
      premultipliedAlpha: true,
    },
  });

  map.on('error', event => {
    const error = event.error;
    const detail = error?.stack ?? String(error ?? event);
    errors.push(detail);
    console.error('MAPLIBRE_ERROR ' + detail);
    if (detail.includes("reading 'getExtension'")) {
      report({
        ok: false,
        error: detail,
        activeBackend: map.painter?.device?.type ?? 'initializing',
        adapter: adapterSummary,
        maplibreHead: '9a4a57714b738423304c8a77030facd72ff7bee7',
      });
    }
  });

  map.once('load', () => {
    const activeBackend = map.painter?.device?.type ?? 'unknown';
    if (activeBackend !== 'webgpu') {
      report({ ok: false, error: 'MapLibre fell back from WebGPU', activeBackend, errors });
      map.remove();
      return;
    }

    const rafIntervals = [];
    const renderIntervals = [];
    let previousRaf = 0;
    let previousRender = 0;
    let renders = 0;
    let frames = 0;
    const targetFrames = 600;
    const startedAt = performance.now();
    map.on('render', () => {
      const now = performance.now();
      if (previousRender) renderIntervals.push(now - previousRender);
      previousRender = now;
      renders++;
    });

    const frame = now => {
      if (previousRaf) rafIntervals.push(now - previousRaf);
      previousRaf = now;
      const phase = frames * 0.025;
      map.jumpTo({
        center: [Math.sin(phase) * 70, Math.cos(phase * 0.7) * 25],
        zoom: 2.2 + 0.45 * Math.sin(phase * 0.6),
      });
      frames++;
      if (frames < targetFrames) {
        requestAnimationFrame(frame);
        return;
      }
      setTimeout(() => {
        const elapsed = performance.now() - startedAt;
        const percentile = (values, p) => {
          const sorted = [...values].sort((a, b) => a - b);
          return sorted.length ? Number(sorted[Math.floor((sorted.length - 1) * p)].toFixed(6)) : null;
        };
        report({
          ok: errors.length === 0 && activeBackend === 'webgpu',
          maplibreVersion: '6.6.0-webgpu-backend-poc',
          maplibreBackend: activeBackend,
          adapter: adapterSummary,
          maplibreHead: '9a4a57714b738423304c8a77030facd72ff7bee7',
          featureCount: features.length,
          canvasCssSize: `${map.getCanvas().clientWidth}x${map.getCanvas().clientHeight}`,
          canvasPixelSize: `${map.getCanvas().width}x${map.getCanvas().height}`,
          frames,
          renderEvents: renders,
          elapsedMs: Number(elapsed.toFixed(3)),
          fps: Number(((frames - 1) * 1000 / elapsed).toFixed(3)),
          rafP95Ms: percentile(rafIntervals, 0.95),
          renderP95Ms: percentile(renderIntervals, 0.95),
          errors,
        });
        map.remove();
      }, 250);
    };
    requestAnimationFrame(frame);
  });
}
