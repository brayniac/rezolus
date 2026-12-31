// The fidelity markers as the dashboard drives them: one fidelity request
// for a page once its charts have their data, none more while it is shown
// or when it is entered again unchanged, and one more after a zoom or a
// step change; the request carries what each chart was fetched with; the
// degraded chart has the marker in its header and the others have none.
// Drives the real route table, section load and Group from initDashboard,
// with ViewerApi stubbed.
import { test } from 'node:test';
import assert from 'node:assert/strict';

// The components touch the DOM at import; a vnode-returning `m` and a few
// stubs are enough to render them in node. These globals are safe only
// because `node --test` runs each file in its own process.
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

const { ViewerApi } = await import('../src/viewer/assets/lib/viewer_api.js');

const META = { minTime: 0, maxTime: 600, interval: 1 };
ViewerApi.getMetadata = async () => ({ status: 'success', data: META });
ViewerApi.getMode = async () => ({ live: false });
const PLOTS = [
    { promql_query: 'sum(irate(cpu_usage[5m]))', opts: { id: 'busy', title: 'Busy', type: 'line' } },
    { promql_query: 'slow_gauge', opts: { id: 'slow', title: 'Slow', type: 'line' } },
    // No series: the Group draws nothing, and nothing is asked about it.
    { promql_query: 'nothing_here', opts: { id: 'empty', title: 'Empty', type: 'line' } },
];
const section = () => ({
    groups: [{ id: 'g', name: 'Usage', subgroups: [{ plots: PLOTS.map((p) => ({ ...p, opts: { ...p.opts } })) }] }],
    metadata: {},
    interval: 1,
});
ViewerApi.getSection = async (key) => (key === 'cpu' || key === 'memory' ? section() : null);
// Each range query, as sent, so the test can check the fidelity request
// carries what each chart was fetched with.
const ranges = [];
ViewerApi.queryRange = async (query, start, end, step) => {
    ranges.push({ query, start, end, step });
    if (query === 'nothing_here') return { status: 'success', data: { resultType: 'matrix', result: [] } };
    return { status: 'success', data: { resultType: 'matrix', result: [{ metric: {}, values: [[start, '1'], [end, '2']] }] } };
};
ViewerApi.queryRangeDisplay = async () => { throw new Error('no display transport'); };

const DEGRADED = {
    verdict: 'degraded', step: 1, plotted_step: 1, statistic: 'point', evaluations_per_point: 1,
    metrics: [{
        metric: 'slow_gauge', selector: 'slow_gauge', kind: 'gauge', measured: true, samples: 10,
        median_interval: 60, min_interval: 60, max_interval: 60, jitter: 0, gaps: [],
    }],
    degraded: [{ reason: 'coarse', selector: 'slow_gauge', median_interval: 60, plotted_step: 1 }],
    unknown: [], absent: [],
};
const FAITHFUL = { ...DEGRADED, verdict: 'faithful', degraded: [] };

// Each fidelity batch request, as sent.
const batches = [];
ViewerApi.getFidelityBatch = async (body) => {
    batches.push(body);
    return {
        status: 'success',
        data: body.charts.map((c) => ({ id: c.id, status: 'success', data: c.id === 'slow' ? DEGRADED : FAITHFUL })),
    };
};
ViewerApi.getFidelity = async () => { throw new Error('the dashboard asks per page, not per chart'); };

const app = await import('../src/viewer/assets/lib/app.js');
const { fidelityText } = await import('../src/viewer/assets/lib/features/fidelity_panel.js');

app.bootstrapSharedSections([{ route: '/cpu', name: 'CPU' }, { route: '/memory', name: 'Memory' }]);
app.initDashboard({});

const walk = (node, out = []) => {
    if (node == null || typeof node !== 'object') return out;
    if (Array.isArray(node)) { node.forEach((n) => walk(n, out)); return out; }
    out.push(node);
    walk(node.children, out);
    return out;
};
const settle = async () => {
    for (let i = 0; i < 20; i++) await new Promise((r) => setTimeout(r, 0));
};

// Enter the page at `route` and render it: the vnode tree of its Main,
// SectionContent and Group views.
// As mithril does, m.route.get() names the last route while onmatch runs.
const enter = async (route) => {
    currentRoute = '/elsewhere';
    const view = routes['/:section'].onmatch({ section: route.slice(1) }, route);
    currentRoute = route;
    await settle();
    return view;
};
const render = (view) => {
    const main = view.view();
    const tree = walk(main.tag.view({ attrs: main.attrs }));
    const content = tree.find((n) => n.tag === app.SectionContent);
    const groups = walk(content.tag.view({ attrs: content.attrs }))
        .filter((n) => n.tag && typeof n.tag === 'object' && n.tag.view && n.attrs && n.attrs.sectionRoute);
    const drawn = groups.flatMap((g) => walk(g.tag.view({ attrs: g.attrs })));
    const topNav = tree.find((n) => n.attrs && typeof n.attrs.onGranularityChange === 'function');
    return { drawn, topNav };
};
const markers = (drawn) => drawn.filter((n) => n.tag === 'a.chart-fidelity-marker');

test('one request per page and one more per zoom or step change; the degraded chart is marked', async () => {
    const view = await enter('/cpu');
    assert.equal(batches.length, 1, 'one request once the page\'s charts have their data');
    const body = batches[0];
    assert.deepEqual(body.charts.map((c) => c.id), ['busy', 'slow']);
    // The page's range and step are those the charts were fetched with.
    const fetched = ranges.find((r) => r.query === 'slow_gauge');
    assert.deepEqual([body.start, body.end, body.step], [fetched.start, fetched.end, fetched.step]);
    assert.equal(body.charts[1].query, 'slow_gauge');

    let { drawn, topNav } = render(view);
    const found = markers(drawn);
    assert.equal(found.length, 1, 'only the degraded chart is marked');
    const t = fidelityText(DEGRADED);
    assert.equal(found[0].attrs.title, [t.headline, ...t.reasons].join('\n'));
    assert.equal(found[0].attrs.href, '?fidelity=1#/cpu/chart/slow');

    // Redraws and entering the page again unchanged send nothing.
    render(view);
    render(view);
    await enter('/cpu');
    await settle();
    assert.equal(batches.length, 1, 'nothing more while the page is unchanged');

    // A zoom: the time bar's drill-down refetches the window.
    topNav.attrs.onRangeChange({ start: 100, end: 200 });
    await settle();
    assert.equal(batches.length, 2, 'one more after a zoom');
    assert.deepEqual([batches[1].start, batches[1].end], [100, 200]);
    ({ drawn, topNav } = render(view));
    assert.equal(markers(drawn).length, 1);

    // A step change: the section is fetched again at the new step.
    await topNav.attrs.onGranularityChange(5);
    await settle();
    assert.equal(batches.length, 3, 'one more after a step change');
    assert.equal(batches[2].step, 5);

    // Another page is asked about once.
    await enter('/memory');
    assert.equal(batches.length, 4);
    await enter('/memory');
    assert.equal(batches.length, 4);
});
