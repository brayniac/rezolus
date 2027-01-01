// Where the dashboard's fidelity markers are not shown, and the heatmap
// rule: no request (and no marker) in a comparison, for a live agent or a
// recording still being written; none in the Group of a comparison even
// with a verdict at hand; and while the heatmap is on, histogram charts
// are neither asked about nor marked, since the marker's link opens the
// expanded chart in percentile mode. Each case initializes the dashboard
// again in this process (tests/support/fidelity_page.mjs).
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { app, batches, ranges, enter, render, markedIds, settle } from './support/fidelity_page.mjs';

const pf = app.getPageFidelity();
const init = (config) => {
    app.stopRefreshing?.();
    app.clearViewerCaches();
    app.initDashboard(config);
};

test('while the heatmap is on, histogram charts are not asked about and not marked', async () => {
    init({});
    let view = await enter('/cpu');
    assert.deepEqual(batches.at(-1).charts.map((c) => c.id), ['busy', 'slow', 'hist']);
    let { drawn } = render(view);
    assert.deepEqual(markedIds(drawn), ['slow', 'hist']);
    const toggle = () => render(view).heatmapButton.attrs.onclick();
    const before = batches.length;
    await toggle();
    await settle();
    assert.ok(app.getHeatmapEnabled());
    assert.equal(batches.length, before + 1, 'switching the heatmap asks again');
    assert.deepEqual(batches.at(-1).charts.map((c) => c.id), ['busy', 'slow']);
    ({ drawn } = render(view));
    assert.deepEqual(markedIds(drawn), ['slow']);
    // Even with a verdict for it at hand, the histogram chart is not marked.
    await pf.request('/cpu', [{ id: 'hist', params: { query: 'h', start: 0, end: 600, step: 1 } }]);
    assert.ok(pf.get('/cpu', 'hist'));
    assert.deepEqual(markedIds(render(view).drawn), []);
    await toggle();
    await settle();
    assert.equal(app.getHeatmapEnabled(), false);
    view = await enter('/cpu');
    assert.deepEqual(batches.at(-1).charts.map((c) => c.id), ['busy', 'slow', 'hist']);
});

for (const [name, config] of [
    ['a comparison', { compareMode: true }],
    ['a live agent', { liveMode: true }],
    ['a recording still being written', { following: true }],
]) {
    test(`${name} is not asked about`, async () => {
        init(config);
        const before = batches.length;
        await enter('/memory');
        await enter('/cpu');
        assert.equal(batches.length, before);
        app.stopRefreshing?.();
    });
}

test('a live agent\'s or a followed recording\'s cached page is not fetched again on entry', async () => {
    for (const config of [{ liveMode: true }, { following: true }]) {
        init(config);
        await enter('/cpu');
        await enter('/memory');
        // As the live refresh caches a poll's body (script.js): no window noted.
        app.cacheSectionResponse('cpu', { ...app.sectionResponseCache.cpu });
        const r = ranges.length;
        await enter('/cpu');
        assert.equal(ranges.slice(r).filter((q) => q.query === 'slow_gauge').length, 0, JSON.stringify(config));
        app.stopRefreshing?.();
    }
});

test('a comparison\'s charts have no marker, even with a verdict at hand', async () => {
    init({ compareMode: true });
    const view = await enter('/cpu');
    await pf.request('/cpu', [{ id: 'slow', params: { query: 'slow_gauge', start: 0, end: 600, step: 1 } }]);
    assert.equal(pf.get('/cpu', 'slow').verdict, 'degraded');
    const { drawn } = render(view);
    assert.ok(drawn.some((n) => n.tag === 'div.chart-header'), 'the charts are drawn');
    assert.deepEqual(markedIds(drawn), []);
});

test('a comparison fetches at a full-width budget, the dashboard otherwise at a half-width one', async () => {
    const { pixelBudget } = await import('../src/viewer/assets/lib/data.js');
    const saved = window.innerWidth;
    window.innerWidth = 1440;
    try {
        init({ compareMode: true });
        assert.equal(pixelBudget() / 4, 300, 'a comparison at 1440px: 300 points a chart');
        init({});
        assert.equal(Math.round(pixelBudget() / 4), 148, 'outside one: 148');
    } finally {
        window.innerWidth = saved;
    }
});

test('a link to a service chart keeps its route when the file metadata names no services (the server)', () => {
    for (const hash of ['#/service/svc/chart/slow', '#/service/svc']) {
        window.location.hash = hash;
        init({ fileMetadata: {} });
        assert.equal(window.location.hash, hash);
    }
    // A service this load does not have is still dropped.
    window.location.hash = '#/service/other/chart/slow';
    init({ fileMetadata: {} });
    assert.equal(window.location.hash, '');
    window.location.hash = '#/cpu';
});
