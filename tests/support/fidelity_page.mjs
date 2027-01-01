// The dashboard as the fidelity marker tests drive it: the real route
// table, section load and Group from app.js's initDashboard, with
// ViewerApi stubbed. Import it from a test file (each `node --test` file
// is its own process, which makes the globals below safe), then call
// `app.initDashboard(config)`.
//
// Sections: every key in SECTIONS serves the same three plots, one of
// them a histogram; `slow` and `hist` are answered `degraded`, the
// others `faithful`. `gate` holds range queries (and `gateBatch` fidelity
// batches) until released.

// The components touch the DOM at import; a vnode-returning `m` and a few
// stubs are enough to render them in node.
const isVnode = (x) => x != null && typeof x === 'object' && 'tag' in x;
globalThis.m = (tag, ...rest) => {
    const attrs = rest.length && rest[0] != null && typeof rest[0] === 'object'
        && !Array.isArray(rest[0]) && !isVnode(rest[0]) ? rest.shift() : {};
    return { tag, attrs, children: rest.length === 1 ? rest[0] : rest };
};
let routes = null;
let currentRoute = '/cpu';
globalThis.m.route = Object.assign((root, def, table) => { routes = table; }, {
    get: () => currentRoute, set(r) { currentRoute = r; }, prefix: '#',
});
globalThis.m.request = async () => ({ status: 'success', data: [] });
globalThis.m.mount = () => {};
globalThis.m.trust = (s) => s;
globalThis.m.redraw = () => {};
globalThis.m.redraw.sync = () => {};
globalThis.requestAnimationFrame = () => 0;
globalThis.window = {
    addEventListener() {}, removeEventListener() {}, location: { search: '', hash: '#/cpu', pathname: '/' },
    history: {
        replaceState(_s, _t, url) {
            const q = url.indexOf('?');
            const h = url.indexOf('#');
            window.location.search = q < 0 ? '' : url.slice(q, h < 0 ? url.length : h);
        },
    },
    scrollTo() {},
    matchMedia: () => ({ matches: false, addEventListener() {} }),
};
globalThis.document = {
    documentElement: { dataset: {}, getAttribute() {}, setAttribute() {} },
    addEventListener() {}, body: { appendChild() {} }, getElementById: () => null, querySelector: () => null,
    createElement: () => ({
        style: {}, classList: { add() {}, remove() {} }, appendChild() {}, remove() {},
        setAttribute() {}, addEventListener() {}, querySelector: () => null,
    }),
    querySelectorAll: () => [], title: '',
};
const storage = new Map();
globalThis.localStorage = {
    getItem: (k) => storage.get(k) ?? null, setItem: (k, v) => storage.set(k, v), removeItem: (k) => storage.delete(k),
};
globalThis.sessionStorage = globalThis.localStorage;
globalThis.fetch = async () => ({ ok: false, status: 404, json: async () => ({}), text: async () => '' });
globalThis.getComputedStyle = () => ({ getPropertyValue: () => '' });

export const { ViewerApi } = await import('../../src/viewer/assets/lib/viewer_api.js');

const META = { minTime: 0, maxTime: 600, interval: 1 };
ViewerApi.getMetadata = async () => ({ status: 'success', data: META });
ViewerApi.getMode = async () => ({ live: false });
const PLOTS = [
    { promql_query: 'sum(irate(cpu_usage[5m]))', opts: { id: 'busy', title: 'Busy', type: 'line' } },
    { promql_query: 'slow_gauge', opts: { id: 'slow', title: 'Slow', type: 'line' } },
    // No series: the Group draws nothing, and nothing is asked about it.
    { promql_query: 'nothing_here', opts: { id: 'empty', title: 'Empty', type: 'line' } },
    { promql_query: 'histogram_quantiles([0.5, 0.99], slow_latency)', opts: { id: 'hist', title: 'Latency', type: 'histogram' } },
];
export const SECTIONS = new Set(['cpu', 'memory', 'disk', 'gpu', 'network', 'cgroups', 'service/svc']);
const section = () => ({
    groups: [{ id: 'g', name: 'Usage', subgroups: [{ plots: PLOTS.map((p) => ({ ...p, opts: { ...p.opts } })) }] }],
    metadata: {},
    interval: 1,
});
ViewerApi.getSection = async (key) => (SECTIONS.has(key) ? section() : null);

// A gate: `hold()` makes later waits pend until `release()`.
const makeGate = () => {
    let held = null;
    return {
        hold() { if (!held) { let r; held = { p: new Promise((res) => { r = res; }), r }; } },
        release() { if (held) { held.r(); held = null; } },
        wait: () => (held ? held.p : Promise.resolve()),
        get held() { return held != null; },
    };
};
export const gate = makeGate();
export const gateBatch = makeGate();

// Each range query, as sent, so a test can check the fidelity request
// carries what each chart was fetched with.
export const ranges = [];
ViewerApi.queryRange = async (query, start, end, step) => {
    ranges.push({ query, start, end, step });
    await gate.wait();
    if (query === 'nothing_here') return { status: 'success', data: { resultType: 'matrix', result: [] } };
    return { status: 'success', data: { resultType: 'matrix', result: [{ metric: {}, values: [[start, '1'], [end, '2']] }] } };
};
ViewerApi.queryRangeDisplay = async () => { throw new Error('no display transport'); };

export const DEGRADED = {
    verdict: 'degraded', step: 1, plotted_step: 1, statistic: 'point', evaluations_per_point: 1,
    metrics: [{
        metric: 'slow_gauge', selector: 'slow_gauge', kind: 'gauge', measured: true, samples: 10,
        median_interval: 60, min_interval: 60, max_interval: 60, jitter: 0, gaps: [],
    }],
    degraded: [{ reason: 'coarse', selector: 'slow_gauge', median_interval: 60, plotted_step: 1 }],
    unknown: [], absent: [],
};
export const FAITHFUL = { ...DEGRADED, verdict: 'faithful', degraded: [] };
const DEGRADED_IDS = new Set(['slow', 'hist']);

// Each fidelity batch request, as sent, and each one aborted.
export const batches = [];
export const aborted = [];
ViewerApi.getFidelityBatch = async (body, { signal } = {}) => {
    batches.push(body);
    await new Promise((resolve, reject) => {
        gateBatch.wait().then(resolve);
        signal?.addEventListener('abort', () => {
            aborted.push(body);
            reject(Object.assign(new Error('aborted'), { name: 'AbortError' }));
        });
    });
    return {
        status: 'success',
        data: body.charts.map((c) => ({
            id: c.id, status: 'success', data: DEGRADED_IDS.has(c.id) ? DEGRADED : FAITHFUL,
        })),
    };
};
ViewerApi.getFidelity = async () => { throw new Error('the dashboard asks per page, not per chart'); };

export const app = await import('../../src/viewer/assets/lib/app.js');
export const { fidelityText } = await import('../../src/viewer/assets/lib/features/fidelity_panel.js');

app.bootstrapSharedSections([...SECTIONS].map((k) => ({ route: `/${k}`, name: k })));

const walk = (node, out = []) => {
    if (node == null || typeof node !== 'object') return out;
    if (Array.isArray(node)) { node.forEach((n) => walk(n, out)); return out; }
    out.push(node);
    walk(node.children, out);
    return out;
};
export const settle = async () => {
    for (let i = 0; i < 20; i++) await new Promise((r) => setTimeout(r, 0));
};

// The route table entry `route` (e.g. '/:section') matches `path`; enter it
// as mithril does (m.route.get() names the last route while onmatch runs).
const match = (path) => {
    const parts = path.split('/').slice(1);
    for (const [pattern, def] of Object.entries(routes)) {
        const pp = pattern.split('/').slice(1);
        if (pp.length !== parts.length) continue;
        const params = {};
        if (pp.every((p, i) => (p.startsWith(':') ? ((params[p.slice(1)] = parts[i]), true) : p === parts[i]))) {
            return { def, params };
        }
    }
    throw new Error(`no route for ${path}`);
};

// Enter the page at `path` and wait for it: its route's view.
export const enter = async (path, { wait = true } = {}) => {
    const { def, params } = match(path);
    const from = currentRoute;
    currentRoute = from === path ? '/elsewhere' : from;
    const view = def.onmatch(params, path);
    currentRoute = path;
    if (wait) await settle();
    return view;
};

// Render a section page's view: every vnode its Groups draw, the TopNav
// and the heatmap button.
export const render = (view) => {
    const main = view.view();
    const tree = walk(main.tag.view({ attrs: main.attrs }));
    const content = tree.find((n) => n.tag === app.SectionContent);
    const page = content ? walk(content.tag.view({ attrs: content.attrs })) : [];
    const groups = page
        .filter((n) => n.tag && typeof n.tag === 'object' && n.tag.view && n.attrs && n.attrs.sectionRoute);
    const drawn = groups.flatMap((g) => walk(g.tag.view({ attrs: g.attrs })));
    const topNav = tree.find((n) => n.attrs && typeof n.attrs.onGranularityChange === 'function');
    // The section's SHOW HEATMAPS / SHOW PERCENTILES button.
    const heatmapButton = page.find((n) => n.tag === 'button.section-action-btn'
        && /HEATMAPS|PERCENTILES/.test(String(n.children)));
    return { drawn, topNav, groups, heatmapButton, page };
};
export const markers = (drawn) => drawn.filter((n) => n.tag === 'a.chart-fidelity-marker');
export const markedIds = (drawn) => markers(drawn).map((n) => decodeURIComponent(n.attrs.href.split('/chart/')[1]));
