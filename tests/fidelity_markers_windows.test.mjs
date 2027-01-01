// The fidelity markers when the window changes on another page: a zoom
// refetches only the page shown, so a cached page entered afterwards holds
// charts of the old window. It is fetched again for the current window and
// asked about once its charts are in; nothing is sent for the old window,
// and no marker from it is shown. Also: returning to a page (or switching
// its heatmap) while its zoom is still being fetched, and the GPU and
// service-instance selections, which drop the verdicts of the pages they
// refetch. Drives the real route table, section load and Group from
// initDashboard (tests/support/fidelity_page.mjs).
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { parseViewState } from '../src/viewer/assets/lib/ui/url_state.js';
import {
    app, batches, ranges, gate, enter, render, markers, settle,
} from './support/fidelity_page.mjs';

app.initDashboard({ fileMetadata: { service_instances: { svc: [{ id: '0' }, { id: '1' }] } } });
const pf = app.getPageFidelity();

// The range queries of the slow chart sent since `from` (an index into
// `ranges`): one per fetch of a page.
const slowFetches = (from) => ranges.slice(from).filter((r) => r.query === 'slow_gauge');
const span = (b) => [b.start, b.end];
// The link's from/to, as the marker's href carries them.
const linkRange = (href) => {
    const v = parseViewState(href.split('#')[0]);
    return [v.from, v.to];
};

test('a page cached before a zoom elsewhere is fetched again for the window and asked about once', async () => {
    await enter('/cpu');
    const memory = await enter('/memory');
    assert.equal(batches.length, 2);
    render(memory).topNav.attrs.onRangeChange({ start: 100, end: 200 });
    await settle();
    assert.equal(batches.length, 3, 'the zoomed page is asked about');
    assert.deepEqual(span(batches[2]), [100, 200]);

    const r = ranges.length;
    const cpu = await enter('/cpu');
    const refetched = slowFetches(r);
    assert.equal(refetched.length, 1, 'the cached page is fetched again');
    assert.deepEqual(span(refetched[0]), [100, 200]);
    assert.equal(batches.length, 4, 'one request, once its charts are in');
    assert.deepEqual(span(batches[3]), [100, 200]);
    const found = markers(render(cpu).drawn);
    assert.equal(found.length, 2);
    // The marker's link opens the same window the verdict is about.
    assert.deepEqual(linkRange(found[0].attrs.href), [100, 200]);

    // Entering either page again with the window unchanged fetches and
    // sends nothing.
    const r2 = ranges.length;
    await enter('/memory');
    await enter('/cpu');
    assert.equal(slowFetches(r2).length, 0, 'a page fetched for the window is not fetched again');
    assert.equal(batches.length, 4);
});

test('a page loaded while zoomed is fetched again for the whole recording after a reset elsewhere', async () => {
    // Both pages were fetched for [100, 200] by the test before.
    const memory = await enter('/memory');
    render(memory).topNav.attrs.onRangeReset();
    await settle();
    const n = batches.length;
    assert.equal(batches.at(-1).start, 0, 'the reset page is asked about for the whole recording');

    const r = ranges.length;
    const cpu = await enter('/cpu');
    const refetched = slowFetches(r);
    assert.equal(refetched.length, 1);
    assert.equal(refetched[0].start, 0);
    assert.equal(batches.length, n + 1);
    assert.equal(batches.at(-1).start, 0);
    const found = markers(render(cpu).drawn);
    assert.equal(found.length, 2);
    assert.deepEqual(linkRange(found[0].attrs.href), [null, null], 'no window in the link');
});

test('returning to a page, or switching its heatmap, while its zoom is fetched sends nothing for the old window', async () => {
    const cpu = await enter('/cpu');
    assert.equal(markers(render(cpu).drawn).length, 2);
    const n = batches.length;
    gate.hold();
    render(cpu).topNav.attrs.onRangeChange({ start: 300, end: 400 });
    await settle();
    const r = ranges.length;
    // Away and back while the window's queries are pending.
    await enter('/memory');
    const back = await enter('/cpu');
    // /memory, fetched for the whole recording, is fetched again; /cpu,
    // whose fetch for the window is on its way, is not fetched twice.
    assert.equal(slowFetches(r).length, 1, 'only /memory is fetched again');
    assert.equal(batches.length, n, 'no request while the page\'s charts are a mix of two windows');
    assert.equal(markers(render(back).drawn).length, 0, 'and no marker');
    // The heatmap switched on and off meanwhile.
    // (The button reads LOADING while the heatmaps are fetched: keep it.)
    const heatmapButton = render(back).heatmapButton;
    heatmapButton.attrs.onclick();
    await settle();
    heatmapButton.attrs.onclick();
    await settle();
    assert.equal(batches.length, n, 'no request from the heatmap switch either');
    assert.equal(markers(render(back).drawn).length, 0);

    gate.release();
    await settle();
    const after = batches.slice(n);
    assert.ok(after.length >= 1, 'asked once the window is in');
    for (const b of after) assert.deepEqual(span(b), [300, 400], 'every request is for the window');
    assert.equal(new Set(after.map((b) => JSON.stringify(b))).size, after.length, 'no request twice');
    assert.equal(markers(render(back).drawn).length, 2);
    render(back).topNav.attrs.onRangeReset();
    await settle();
});

test('a GPU selection drops the built-in pages\' verdicts', async () => {
    const gpu = await enter('/gpu');
    await settle();
    assert.ok(pf.get('/gpu', 'slow'));
    assert.ok(pf.get('/cpu', 'slow'));
    gate.hold();
    const changing = render(gpu).topNav.attrs.onGpuChange([{ vendor: null, id: '0' }]);
    await settle();
    assert.equal(pf.get('/gpu', 'slow'), null, 'the page refetched has no verdict');
    assert.equal(pf.get('/cpu', 'slow'), null, 'nor another built-in page, whose cache is dropped');
    gate.release();
    await changing;
    await settle();
});

test('a service instance selection drops that service page\'s verdicts', async () => {
    const svc = await enter('/service/svc');
    await settle();
    assert.ok(pf.get('/service/svc', 'slow'));
    const select = render(svc).page.find((n) => n.tag === 'select.instance-select');
    assert.ok(select, 'the service page has an instance selector');
    gate.hold();
    const before = batches.length;
    select.attrs.onchange({ target: { value: '1' } });
    await settle();
    assert.equal(pf.get('/service/svc', 'slow'), null);
    gate.release();
    await settle();
    assert.equal(batches.length, before + 1, 'asked again once the instance\'s charts are in');
    assert.ok(pf.get('/service/svc', 'slow'));
});

