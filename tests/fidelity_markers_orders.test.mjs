// A page's markers when its fetches and the window's changes interleave.
// One rule: a page counts as fetched for the current window only when a
// fetch for that window ran to its end with no query failing; until then
// it is not asked about, and entering it fetches it again (once per entry).
// Each case starts from an empty cache at the whole recording, and checks
// that the page entered last shows every chart fetched for the window, is
// asked about for that window, and has its markers. Drives the real route
// table, section load and Group from initDashboard
// (tests/support/fidelity_page.mjs).
import { test } from 'node:test';
import assert from 'node:assert/strict';
import {
    app, batches, ranges, enter, render, markedIds, settle, ViewerApi,
} from './support/fidelity_page.mjs';

const { processDashboardData, pixelBudget } = await import('../src/viewer/assets/lib/data.js');

app.initDashboard({});
const FULL = [0, 600];

// Hold the range queries `hold(query, start)` accepts until `release()`.
const answer = ViewerApi.queryRange;
let hold = null;
let waiting = [];
let failing = false;
ViewerApi.queryRange = async (query, start, ...rest) => {
    if (hold && hold(query, start, rest[1])) await new Promise((r) => waiting.push(r));
    if (failing) throw new Error('backend down');
    return answer(query, start, ...rest);
};
const release = () => {
    hold = null;
    waiting.splice(0).forEach((r) => r());
};

// Every plot of a cached page -> the range it was fetched for.
const fetchedRanges = (section) => {
    const body = app.sectionResponseCache[section];
    const out = {};
    for (const g of body?.groups || []) {
        for (const sg of g.subgroups || []) {
            for (const p of sg.plots || []) out[p.opts.id] = p.fetched ? [p.fetched.start, p.fetched.end] : null;
        }
    }
    return out;
};

// The page at `path`, entered last, is right for `win`: every chart the
// page had is there, fetched for `win`; the last request is for `win`, and
// the degraded charts are marked.
const assertCurrent = (view, section, win, msg = '') => {
    const f = fetchedRanges(section);
    for (const id of ['busy', 'slow', 'hist']) assert.ok(id in f, `${msg}: ${id} is there`);
    for (const [id, r] of Object.entries(f)) {
        if (id === 'empty') continue;
        assert.deepEqual(r, win, `${msg}: ${id} fetched for the window`);
    }
    const last = batches.at(-1);
    assert.deepEqual([last.start, last.end], win, `${msg}: asked about the window`);
    assert.deepEqual(markedIds(render(view).drawn), ['slow', 'hist'], `${msg}: marked`);
};

// Every case starts at the whole recording with nothing cached.
const fresh = async () => {
    release();
    failing = false;
    const v = await enter('/disk');
    render(v).topNav.attrs.onRangeReset();
    await settle();
    app.clearViewerCaches();
    await settle();
};
const zoom = async (view, start, end) => {
    render(view).topNav.attrs.onRangeChange({ start, end });
    await settle();
};
const reset = async (view) => {
    render(view).topNav.attrs.onRangeReset();
    await settle();
};

test('a zoom cut short on a page left for another, then a reset there', async () => {
    await fresh();
    const cpu = await enter('/cpu');
    await enter('/memory');
    await enter('/cpu');
    // Some of the zoom's queries land, the rest are held.
    hold = (q, s) => s === 100 && !q.includes('slow_gauge');
    await zoom(cpu, 100, 200);
    const memory = await enter('/memory');
    await reset(memory);
    release();
    await settle();
    const back = await enter('/cpu');
    await settle();
    assertCurrent(back, 'cpu', FULL, 'back');
});

test('a page still loading when the window changes elsewhere', async () => {
    await fresh();
    await enter('/memory');
    hold = (q) => q.includes('slow_latency');
    await enter('/cpu');
    const memory = await enter('/memory');
    await zoom(memory, 100, 200);
    const n = batches.length;
    const back = await enter('/cpu');
    await settle();
    assert.equal(batches.length, n, 'not asked about while its load runs');
    assert.deepEqual(markedIds(render(back).drawn), []);
    release();
    await settle();
    await settle();
    assertCurrent(back, 'cpu', [100, 200], 'after the load');
});

test('a page not cached yet when the window changes elsewhere', async () => {
    await fresh();
    const memory = await enter('/memory');
    hold = (q, s) => s === 0;
    await enter('/cpu');
    await enter('/memory');
    await zoom(memory, 100, 200);
    const back = await enter('/cpu');
    await settle();
    release();
    await settle();
    await settle();
    assertCurrent(back, 'cpu', [100, 200], 'after the load');
});

test('an entry refetch cut short, then a reset elsewhere', async () => {
    await fresh();
    await enter('/cpu');
    const memory = await enter('/memory');
    await zoom(memory, 100, 200);
    hold = (q, s) => s === 100 && !q.includes('slow_gauge');
    await enter('/cpu');
    await enter('/memory');
    await reset(memory);
    release();
    await settle();
    const back = await enter('/cpu');
    await settle();
    assertCurrent(back, 'cpu', FULL, 'back');
});

test('an entry refetch whose queries all fail is tried once, and again on the next entry', async () => {
    await fresh();
    await enter('/cpu');
    const memory = await enter('/memory');
    await zoom(memory, 100, 200);
    const quiet = console.error;
    console.error = () => {};
    failing = true;
    const r = ranges.length;
    const n = batches.length;
    try {
        await enter('/cpu');
        await settle();
        await settle();
    } finally {
        console.error = quiet;
        failing = false;
    }
    assert.equal(ranges.length, r, 'no query answered while the backend is down');
    assert.equal(batches.length, n, 'a failed refetch is not asked about');
    await enter('/memory');
    const back = await enter('/cpu');
    await settle();
    assertCurrent(back, 'cpu', [100, 200], 'the next entry');
});

test('a page entered again during its early load is asked about once, for every chart', async () => {
    await fresh();
    await enter('/memory');
    hold = (q) => q.includes('slow_latency');
    await enter('/cpu');
    await enter('/memory');
    const n = batches.length;
    const r = ranges.length;
    const back = await enter('/cpu');
    release();
    await settle();
    assert.equal(ranges.slice(r).filter((q) => q.query === 'slow_gauge').length, 0, 'not fetched again');
    const sent = batches.slice(n);
    assert.equal(sent.length, 1);
    assert.deepEqual(sent[0].charts.map((c) => c.id), ['busy', 'slow', 'hist']);
    assertCurrent(back, 'cpu', FULL, 'loaded');
});

// The server shell's overview after an upload, as script.js seeds it.
const seed = async (section) => {
    const token = app.windowToken();
    const body = await ViewerApi.getSection(section);
    const processed = await processDashboardData(body, null, `/${section}`);
    return app.seedSectionResponse(section, processed, token);
};

test('a page a shell seeded is fetched again after a zoom elsewhere', async () => {
    await fresh();
    await seed('cpu');
    const memory = await enter('/memory');
    await zoom(memory, 100, 200);
    const back = await enter('/cpu');
    await settle();
    assertCurrent(back, 'cpu', [100, 200], 'back');
});

test('a page a shell seeds while it is shown is asked about once, and not fetched twice', async () => {
    await fresh();
    const view = await enter('/cpu');
    app.clearViewerCaches();
    const n = batches.length;
    const r0 = ranges.length;
    await seed('cpu');
    await settle();
    assert.equal(batches.length, n + 1);
    assert.equal(ranges.slice(r0).filter((q) => q.query === 'slow_gauge').length, 1, 'fetched once, by the shell');
    const r = ranges.length;
    await enter('/memory');
    const back = await enter('/cpu');
    await settle();
    assert.equal(ranges.slice(r).filter((q) => q.query === 'slow_gauge').length, 1, 'only /memory is fetched');
    assertCurrent(back, 'cpu', FULL, 'seeded');
    void view;
});

test('a chart empty in a zoom made elsewhere comes back after the reset', async () => {
    await fresh();
    const empty = (query, start) => query === 'slow_gauge' && start === 100;
    const inner = ViewerApi.queryRange;
    ViewerApi.queryRange = async (query, start, ...rest) => (empty(query, start)
        ? { status: 'success', data: { resultType: 'matrix', result: [] } }
        : inner(query, start, ...rest));
    try {
        await enter('/cpu');
        const memory = await enter('/memory');
        await zoom(memory, 100, 200);
        await enter('/cpu');
        assert.ok(!('slow' in fetchedRanges('cpu')), 'dropped while it has no data');
        await enter('/memory');
        await reset(memory);
        const back = await enter('/cpu');
        await settle();
        assertCurrent(back, 'cpu', FULL, 'after the reset');
        // The page zoomed itself: the same.
        await zoom(back, 100, 200);
        assert.ok(!('slow' in fetchedRanges('cpu')));
        await reset(back);
        assertCurrent(back, 'cpu', FULL, 'after its own reset');
    } finally {
        ViewerApi.queryRange = inner;
    }
});

test('a new zoom supersedes an entry refetch still running', async () => {
    await fresh();
    await enter('/cpu');
    const memory = await enter('/memory');
    await zoom(memory, 100, 200);
    hold = () => true;
    await enter('/cpu');
    const m2 = await enter('/memory');
    hold = null;
    // Memory's zoom lands; cpu's refetch for [100, 200] is still held.
    hold = (q, s) => s === 100;
    await zoom(m2, 300, 400);
    const back = await enter('/cpu');
    release();
    await settle();
    await settle();
    assertCurrent(back, 'cpu', [300, 400], 'back');
});

test('a zoom that changes only the end is another window', async () => {
    await fresh();
    await enter('/cpu');
    const memory = await enter('/memory');
    await zoom(memory, 100, 200);
    await enter('/cpu');
    await enter('/memory');
    await zoom(memory, 100, 300);
    const back = await enter('/cpu');
    await settle();
    assertCurrent(back, 'cpu', [100, 300], 'back');
});

test('a comparison fetches at a full-width chart\'s budget, and its end restores the half-width one', async () => {
    await fresh();
    globalThis.window.innerWidth = 1440;
    const half = pixelBudget();
    ViewerApi.attachExperiment = async () => null;
    ViewerApi.detachExperiment = async () => {};
    ViewerApi.getFileMetadata = async () => null;
    await app.attachExperiment({ name: 'b.dendro' });
    const full = pixelBudget();
    assert.ok(full > half, `${full} > ${half}`);
    await app.detachExperiment();
    assert.equal(pixelBudget(), half);
});

test('a step change while an entry refetch runs: the page loaded at the new step is asked about', async () => {
    await fresh();
    await enter('/cpu');
    const memory = await enter('/memory');
    await zoom(memory, 100, 200);
    // cpu's refetch for the window at the old step is held.
    hold = (q, s, step) => s === 100 && step !== 5;
    await enter('/cpu');
    const m2 = await enter('/memory');
    await render(m2).topNav.attrs.onGranularityChange(5);
    await settle();
    const back = await enter('/cpu');
    await settle();
    // A step change also returns to the whole recording.
    assertCurrent(back, 'cpu', FULL, 'at the new step');
    assert.equal(batches.at(-1).step, 5);
    release();
    await settle();
    await render(back).topNav.attrs.onGranularityChange(null);
    await settle();
});

test('the caches cleared while an entry refetch runs: the page loaded again is asked about', async () => {
    await fresh();
    await enter('/cpu');
    const memory = await enter('/memory');
    await zoom(memory, 100, 200);
    hold = (q, s) => s === 100;
    await enter('/cpu');
    await enter('/memory');
    app.clearViewerCaches();
    hold = null;
    const n = batches.length;
    const back = await enter('/cpu');
    await settle();
    assert.equal(batches.length, n + 1, 'asked about once loaded');
    assertCurrent(back, 'cpu', [100, 200], 'loaded again');
    release();
    await settle();
});

test('a load with a failing query is fetched again on the next entry', async () => {
    await fresh();
    const inner = ViewerApi.queryRange;
    let down = true;
    ViewerApi.queryRange = async (query, ...rest) => {
        if (down && query === 'slow_gauge') throw new Error('backend down');
        return inner(query, ...rest);
    };
    const quiet = console.error;
    console.error = () => {};
    try {
        const tried = [];
        const spy = ViewerApi.queryRange;
        ViewerApi.queryRange = async (query, ...rest) => {
            if (query === 'slow_gauge') tried.push(query);
            return spy(query, ...rest);
        };
        await enter('/cpu');
        await settle();
        ViewerApi.queryRange = spy;
        assert.equal(tried.length, 1, 'the load is the entry\'s one try');
        assert.ok(!('slow' in fetchedRanges('cpu')));
        down = false;
        await enter('/memory');
        const back = await enter('/cpu');
        await settle();
        assertCurrent(back, 'cpu', FULL, 'the next entry');
    } finally {
        console.error = quiet;
        ViewerApi.queryRange = inner;
    }
});

test('a window left and returned to during a load does not count as the one it started with', async () => {
    await fresh();
    await enter('/memory');
    // cpu's counter query is held at the whole recording; its histogram
    // query, sent once the counters are in, starts under the zoom.
    hold = (q, s) => (q === 'slow_gauge' && s === 0) || (q.includes('slow_latency') && s === 100);
    await enter('/cpu');
    const memory = await enter('/memory');
    await zoom(memory, 100, 200);
    const held = waiting.splice(0, 1);
    held.forEach((r) => r());
    await settle();
    await reset(memory);
    release();
    await settle();
    const back = await enter('/cpu');
    await settle();
    assertCurrent(back, 'cpu', FULL, 'back');
});

test('a superseded zoom drops no chart the zoom after it is fetching', async () => {
    await fresh();
    const inner = ViewerApi.queryRange;
    ViewerApi.queryRange = async (query, start, ...rest) => ((query === 'slow_gauge' && start === 50)
        ? { status: 'success', data: { resultType: 'matrix', result: [] } }
        : inner(query, start, ...rest));
    try {
        const cpu = await enter('/cpu');
        await zoom(cpu, 50, 60);
        assert.ok(!('slow' in fetchedRanges('cpu')), 'empty in the first zoom');
        // The second zoom's queries are held; the third's slow chart too.
        hold = (q, s) => s === 100 || (s === 300 && q === 'slow_gauge');
        await zoom(cpu, 100, 200);
        await zoom(cpu, 300, 400);
        // The second zoom's queries land, superseded; then the third's.
        const second = waiting.splice(0, waiting.length - 1);
        second.forEach((r) => r());
        await settle();
        release();
        await settle();
        assertCurrent(cpu, 'cpu', [300, 400], 'the last zoom');
    } finally {
        ViewerApi.queryRange = inner;
    }
});

test('Back to an expanded chart\'s entry that had no window: the address is put right', async () => {
    await fresh();
    const cpu = await enter('/cpu');
    await zoom(cpu, 100, 200);
    window.location.search = '?fidelity=1';
    await enter('/cpu/chart/slow', { wait: false });
    const { parseViewState } = await import('../src/viewer/assets/lib/ui/url_state.js');
    const v = parseViewState(window.location.search);
    assert.deepEqual([v.from, v.to, v.fidelity], [100, 200, true]);
    await enter('/cpu');
});

test('a click in the sidebar that drops the address\'s query: the marker\'s link keeps the window', async () => {
    await fresh();
    const cpu = await enter('/cpu');
    await zoom(cpu, 100, 200);
    // The server viewer's <base href="/"> resolves mithril's '#/memory'
    // to '/#/memory', with no query.
    window.location.search = '';
    const memory = await enter('/memory');
    await settle();
    const { parseViewState } = await import('../src/viewer/assets/lib/ui/url_state.js');
    const v = parseViewState(window.location.search);
    assert.deepEqual([v.from, v.to], [100, 200], 'the address names the window');
    const links = render(memory).drawn.filter((n) => n.tag === 'a.chart-fidelity-marker').map((n) => n.attrs.href);
    assert.equal(links.length, 2);
    for (const href of links) {
        const w = parseViewState(href.split('#')[0]);
        assert.deepEqual([w.from, w.to, w.fidelity], [100, 200, true], href);
    }
});
