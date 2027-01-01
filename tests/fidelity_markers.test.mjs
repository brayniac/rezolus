// The dashboard's fidelity markers (features/fidelity_markers.js): the
// request one page sends, the state that keeps each page's verdicts and
// sends a request once per distinct set of charts, and the marker itself:
// only for a degraded chart, with the Fidelity panel's words, linking to the
// expanded chart with the panel open.
import { test } from 'node:test';
import assert from 'node:assert/strict';

const isVnode = (x) => x != null && typeof x === 'object' && 'tag' in x;
globalThis.m = (tag, ...rest) => {
    const attrs = rest.length && rest[0] != null && typeof rest[0] === 'object'
        && !Array.isArray(rest[0]) && !isVnode(rest[0]) ? rest.shift() : {};
    return { tag, attrs, children: rest.length === 1 ? rest[0] : rest };
};
globalThis.m.route = Object.assign(() => {}, { get: () => '/cpu', prefix: '#' });
globalThis.window = { location: { search: '?from=10&to=70&demo=demo.dendro', hash: '#/cpu', pathname: '/' } };

const {
    batchRequest, PageFidelity, fidelityMarker, fidelityHref, markerText,
} = await import('../src/viewer/assets/lib/features/fidelity_markers.js');
const { fidelityText } = await import('../src/viewer/assets/lib/features/fidelity_panel.js');
const { parseViewState } = await import('../src/viewer/assets/lib/ui/url_state.js');

const params = (query, extra = {}) => ({
    query, start: 0, end: 60, step: 1, points: 200, rateMode: 'grid', scope: null, ...extra,
});

test('a page\'s request gives the shared range once and each chart\'s own only where it differs', () => {
    const body = batchRequest([
        { id: 'busy', params: params('sum(irate(cpu_usage[5m]))') },
        { id: 'ipc', params: params('ipc', { scope: ['u1', 'u2'] }) },
        { id: 'heat', params: params('sum by (id) (irate(cpu_usage[5m]))', { step: 5, points: null }) },
        { id: 'tile', params: params('x', { drawnStart: -60, drawnEnd: 120 }) },
        { id: 'none', params: null },
        { id: 'raw', params: params('y', { rateMode: 'raw' }) },
    ]);
    assert.deepEqual(body, {
        start: 0,
        end: 60,
        step: 1,
        charts: [
            { id: 'busy', query: 'sum(irate(cpu_usage[5m]))', points: 200 },
            { id: 'ipc', query: 'ipc', scope: 'u1,u2', points: 200 },
            { id: 'heat', query: 'sum by (id) (irate(cpu_usage[5m]))', step: 5 },
            { id: 'tile', query: 'x', points: 200, drawn_start: -60, drawn_end: 120 },
            { id: 'raw', query: 'y', points: 200, rate_mode: 'raw' },
        ],
    });
    assert.equal(batchRequest([]), null);
    assert.equal(batchRequest([{ id: 'a', params: null }]), null);
    // The range most charts share is the page's.
    const mostly = batchRequest([
        { id: 'a', params: params('a', { step: 5 }) },
        { id: 'b', params: params('b') },
        { id: 'c', params: params('c') },
    ]);
    assert.equal(mostly.step, 1);
    assert.equal(mostly.charts[0].step, 5);
    assert.equal(mostly.charts[1].step, undefined);
});

const degraded = {
    verdict: 'degraded',
    step: 1,
    plotted_step: 1,
    statistic: 'point',
    evaluations_per_point: 1,
    metrics: [{
        metric: 'slow', selector: 'slow', kind: 'gauge', measured: true, samples: 2,
        median_interval: 60, min_interval: 60, max_interval: 60, jitter: 0, gaps: [],
    }],
    degraded: [{ reason: 'coarse', selector: 'slow', median_interval: 60, plotted_step: 1 }],
    unknown: [],
    absent: [],
};
const faithful = { ...degraded, verdict: 'faithful', degraded: [] };
const unknown = {
    ...degraded,
    verdict: 'unknown',
    degraded: [],
    metrics: [{ ...degraded.metrics[0], kind: 'gauge_histogram', measured: false }],
    unknown: ['slow'],
};

test('one request per distinct set of charts; an answer to an older request is dropped', async () => {
    const sent = [];
    const resolvers = [];
    const pf = new PageFidelity((body, signal) => {
        sent.push({ body, signal });
        return new Promise((r) => resolvers.push(r));
    });
    const charts = [{ id: 'busy', params: params('q') }];
    const first = pf.request('/cpu', charts);
    pf.request('/cpu', charts);
    pf.request('/cpu', [{ id: 'busy', params: params('q') }]);
    await Promise.resolve();
    assert.equal(sent.length, 1);
    resolvers[0]({ status: 'success', data: [{ id: 'busy', status: 'success', data: degraded }] });
    await first;
    assert.equal(pf.get('/cpu', 'busy').verdict, 'degraded');
    // Asked again with the same charts: nothing sent.
    await pf.request('/cpu', charts);
    assert.equal(sent.length, 1);
    // A zoom: what the charts were fetched with changed.
    const zoomed = [{ id: 'busy', params: params('q', { start: 10, end: 20 }) }];
    const second = pf.request('/cpu', zoomed);
    assert.equal(pf.get('/cpu', 'busy'), null, 'the last answer described another range');
    await Promise.resolve();
    assert.equal(sent.length, 2);
    // A step change before the zoom's answer: the zoom's is aborted, and
    // its late answer does not land.
    const third = pf.request('/cpu', [{ id: 'busy', params: params('q', { step: 5 }) }]);
    await Promise.resolve();
    assert.equal(sent.length, 3);
    assert.equal(sent[1].signal.aborted, true);
    resolvers[1]({ status: 'success', data: [{ id: 'busy', status: 'success', data: degraded }] });
    await second;
    assert.equal(pf.get('/cpu', 'busy'), null);
    resolvers[2]({ status: 'success', data: [{ id: 'busy', status: 'success', data: faithful }] });
    await third;
    assert.equal(pf.get('/cpu', 'busy').verdict, 'faithful');
    // Pages are kept apart.
    assert.equal(pf.get('/memory', 'busy'), null);
});

test('a failed request is sent again on the next load of the page; a chart\'s error leaves it unmarked', async () => {
    let calls = 0;
    const pf = new PageFidelity(async () => {
        calls += 1;
        if (calls === 1) throw new Error('offline');
        return {
            status: 'success',
            data: [
                { id: 'a', status: 'error', error: 'parse error', errorType: 'bad_data' },
                { id: 'b', status: 'success', data: degraded },
            ],
        };
    });
    const warn = console.warn;
    console.warn = () => {};
    try {
        const charts = [{ id: 'a', params: params('a') }, { id: 'b', params: params('b') }];
        await pf.request('/cpu', charts);
        assert.equal(calls, 1);
        await pf.request('/cpu', charts);
        assert.equal(calls, 2);
        assert.equal(pf.get('/cpu', 'a'), null);
        assert.equal(pf.get('/cpu', 'b').verdict, 'degraded');
    } finally {
        console.warn = warn;
    }
});

test('the marker shows for a degraded chart only, in the panel\'s words, linking to the panel', async () => {
    const pf = new PageFidelity(async () => ({
        status: 'success',
        data: [
            { id: 'd', status: 'success', data: degraded },
            { id: 'f', status: 'success', data: faithful },
            { id: 'u', status: 'success', data: unknown },
        ],
    }));
    await pf.request('/cpu', ['d', 'f', 'u'].map((id) => ({ id, params: params(id) })));
    const spec = (id) => ({ promql_query: id, opts: { id } });
    assert.equal(fidelityMarker(pf, '/cpu', spec('f')), null);
    assert.equal(fidelityMarker(pf, '/cpu', spec('u')), null);
    assert.equal(fidelityMarker(pf, '/cpu', spec('missing')), null);
    assert.equal(fidelityMarker(null, '/cpu', spec('d')), null);
    const marker = fidelityMarker(pf, '/cpu', spec('d'));
    assert.equal(marker.tag, 'a.chart-fidelity-marker');
    // The panel's headline and every reason it lists, in its words.
    const t = fidelityText(degraded);
    assert.equal(marker.attrs.title, [t.headline, ...t.reasons].join('\n'));
    assert.match(marker.attrs.title, /Read every 1m, drawn every 1s: about one point in 60/);
    assert.equal(marker.attrs.title, markerText(degraded));
    // Read aloud, it starts with the word it shows.
    assert.equal(marker.attrs['aria-label'], `Fidelity: ${markerText(degraded)}`);
    // The expanded chart, with fidelity=1 beside the view's other keys.
    assert.equal(marker.attrs.href, '?from=10&to=70&demo=demo.dendro&fidelity=1#/cpu/chart/d');
    const [search, hash] = marker.attrs.href.split('#');
    assert.equal(parseViewState(search).fidelity, true);
    assert.equal(hash, '/cpu/chart/d');
});

test('the link names the section\'s route and escapes the chart id', () => {
    assert.equal(fidelityHref('/cpu@host=h2', 'a b/c', '', '#'), '?fidelity=1#/cpu@host=h2/chart/a%20b%2Fc');
    assert.equal(fidelityHref('/service/vllm', 'ttft', '?fidelity=1', '#!'), '?fidelity=1#!/service/vllm/chart/ttft');
});

test('drop and dropWhere forget a page\'s answer and abort one on its way; leave aborts only unanswered pages', async () => {
    const answer = (body) => ({
        status: 'success', data: body.charts.map((c) => ({ id: c.id, status: 'success', data: degraded })),
    });
    const sent = [];
    const pending = [];
    const pf = new PageFidelity((body, signal) => {
        sent.push(body);
        return new Promise((resolve, reject) => {
            pending.push(() => resolve(answer(body)));
            signal?.addEventListener('abort', () => reject(Object.assign(new Error('aborted'), { name: 'AbortError' })));
        });
    });
    const charts = [{ id: 'd', params: params('slow') }];
    const flush = () => new Promise((r) => setTimeout(r, 0));

    // /a answered, /b and /service/x on their way.
    const a = pf.request('/a', charts);
    await flush();
    pending.shift()();
    await a;
    assert.equal(pf.get('/a', 'd').verdict, 'degraded');
    pf.request('/b', charts);
    pf.request('/service/x', charts);
    await flush();
    assert.equal(sent.length, 3);

    // Entering /a: /b and /service/x were not answered, so they are
    // aborted and forgotten; /a keeps its answer.
    pf.leave('/a');
    assert.equal(pf.pages.has('/b'), false);
    assert.equal(pf.pages.has('/service/x'), false);
    assert.equal(pf.get('/a', 'd').verdict, 'degraded');
    // A page forgotten is asked again when it is next entered.
    pf.request('/b', charts);
    await flush();
    assert.equal(sent.length, 4);
    pending.at(-1)();
    await flush();
    assert.equal(pf.get('/b', 'd').verdict, 'degraded');

    // drop forgets one page; dropWhere those its test accepts.
    pf.drop('/a');
    assert.equal(pf.get('/a', 'd'), null);
    assert.equal(pf.get('/b', 'd').verdict, 'degraded');
    const s = pf.request('/service/y', charts);
    await flush();
    pending.at(-1)();
    await s;
    pf.dropWhere((route) => !route.startsWith('/service/'));
    assert.equal(pf.get('/b', 'd'), null);
    assert.equal(pf.get('/service/y', 'd').verdict, 'degraded');
    // The same request after a drop is sent again.
    pf.request('/b', charts);
    await flush();
    assert.equal(sent.length, 6);
});

test('entering a page whose request is on its way does not abort that request', async () => {
    const sent = [];
    const aborts = [];
    const pending = [];
    const pf = new PageFidelity((body, signal) => {
        sent.push(body);
        return new Promise((resolve, reject) => {
            pending.push(() => resolve({
                status: 'success', data: body.charts.map((c) => ({ id: c.id, status: 'success', data: degraded })),
            }));
            signal?.addEventListener('abort', () => {
                aborts.push(body);
                reject(Object.assign(new Error('aborted'), { name: 'AbortError' }));
            });
        });
    });
    const flush = () => new Promise((r) => setTimeout(r, 0));
    pf.request('/cpu', [{ id: 'd', params: params('slow') }]);
    await flush();
    pf.leave('/cpu');
    assert.equal(aborts.length, 0, 'the page entered keeps its request');
    assert.ok(pf.pages.has('/cpu'));
    pending.shift()();
    await flush();
    assert.equal(pf.get('/cpu', 'd').verdict, 'degraded');
    assert.equal(sent.length, 1);
});

test('an answer that arrives after its page was dropped leaves no verdict, even when the request ignored its abort', async () => {
    let resolveLate = null;
    let changes = 0;
    // A transport that never looks at its signal.
    const pf = new PageFidelity((body) => new Promise((resolve) => {
        resolveLate = () => resolve({
            status: 'success', data: body.charts.map((c) => ({ id: c.id, status: 'success', data: degraded })),
        });
    }), () => { changes += 1; });
    const flush = () => new Promise((r) => setTimeout(r, 0));
    const done = pf.request('/cpu', [{ id: 'd', params: params('slow') }]);
    await flush();
    pf.drop('/cpu');
    resolveLate();
    await done;
    await flush();
    assert.equal(pf.get('/cpu', 'd'), null, 'no verdict for a page dropped before its answer');
    assert.equal(pf.pages.has('/cpu'), false);
    assert.equal(changes, 0, 'nothing is redrawn for it');
});
