// The fidelity markers as the dashboard drives them: one fidelity request
// for a page once its charts have their data, none more while it is shown
// or when it is entered again unchanged, and one more after a zoom or a
// step change; the request carries what each chart was fetched with; the
// degraded chart has the marker in its header and the others have none.
// A verdict never outlives the data it was about, and a page entered from
// cache is asked about. Drives the real route table, section load and
// Group from initDashboard (tests/support/fidelity_page.mjs).
import { test } from 'node:test';
import assert from 'node:assert/strict';
import {
    app, batches, aborted, ranges, gate, gateBatch, enter, render, markers, markedIds, settle,
    fidelityText, DEGRADED,
} from './support/fidelity_page.mjs';

app.initDashboard({});
const pf = app.getPageFidelity();

test('one request per page and one more per zoom or step change; the degraded chart is marked', async () => {
    const view = await enter('/cpu');
    assert.equal(batches.length, 1, 'one request once the page\'s charts have their data');
    const body = batches[0];
    assert.deepEqual(body.charts.map((c) => c.id), ['busy', 'slow', 'hist']);
    // The page's range and step are those the charts were fetched with.
    const fetched = ranges.find((r) => r.query === 'slow_gauge');
    assert.deepEqual([body.start, body.end, body.step], [fetched.start, fetched.end, fetched.step]);
    assert.equal(body.charts[1].query, 'slow_gauge');

    let { drawn, topNav } = render(view);
    const found = markers(drawn);
    assert.deepEqual(markedIds(drawn), ['slow', 'hist'], 'only the degraded charts are marked');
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
    assert.equal(markers(drawn).length, 2);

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

test('a zoom drops the page\'s verdicts while its charts are fetched again', async () => {
    const view = await enter('/cpu');
    let { drawn, topNav } = render(view);
    assert.equal(markers(drawn).length, 2);
    const before = batches.length;
    gate.hold();
    topNav.attrs.onRangeChange({ start: 300, end: 400 });
    await settle();
    // The charts are being redrawn for the window: no marker describes
    // the range they showed before.
    ({ drawn } = render(view));
    assert.equal(markers(drawn).length, 0, 'no marker while the zoom\'s queries are pending');
    gate.release();
    await settle();
    assert.equal(batches.length, before + 1);
    ({ drawn } = render(view));
    assert.equal(markers(drawn).length, 2);
});

test('a step change drops every page\'s verdicts, so a page returned to is not marked from the old step', async () => {
    await enter('/memory');
    await enter('/cpu');
    const { topNav } = render(await enter('/cpu'));
    assert.ok(pf.get('/memory', 'slow'), '/memory was answered');
    gate.hold();
    const changing = topNav.attrs.onGranularityChange(10);
    await settle();
    assert.equal(pf.get('/memory', 'slow'), null, 'the other page\'s answer is dropped');
    assert.equal(pf.get('/cpu', 'slow'), null, 'the page\'s own answer is dropped');
    // Back to /memory while /cpu's queries are pending: fetched anew, and
    // asked about at the new step.
    const back = enter('/memory', { wait: false });
    await settle();
    assert.equal(pf.get('/memory', 'slow'), null);
    gate.release();
    await changing;
    const view = await back;
    await settle();
    assert.equal(batches.at(-1).step, 10);
    assert.equal(markers(render(view).drawn).length, 2);
});

test('a page loaded by its expanded chart is asked about when it is entered', async () => {
    const before = batches.length;
    // The expanded chart loads the section while its own route is shown.
    await enter('/disk/chart/slow');
    assert.equal(batches.length, before, 'nothing is asked for a page not shown');
    const view = await enter('/disk');
    assert.equal(batches.length, before + 1, 'entering the cached page asks once');
    assert.equal(markers(render(view).drawn).length, 2);
});

test('a service page loaded by its expanded chart is asked about when it is entered', async () => {
    const before = batches.length;
    await enter('/service/svc/chart/slow');
    assert.equal(batches.length, before);
    await enter('/service/svc');
    assert.equal(batches.length, before + 1, 'entering the cached service page asks once');
    assert.equal(batches.at(-1).charts.length, 3);
    assert.ok(pf.get('/service/svc', 'slow'));
});

test('a node change drops the built-in pages\' verdicts and keeps the service pages\'', async () => {
    assert.ok(pf.get('/service/svc', 'slow'));
    await enter('/memory');
    const { topNav } = render(await enter('/memory'));
    assert.ok(pf.get('/memory', 'slow'));
    gate.hold();
    const changing = topNav.attrs.onNodeChange('other');
    await settle();
    assert.equal(pf.get('/memory', 'slow'), null);
    assert.ok(pf.get('/service/svc', 'slow'), 'a service page is not fetched again, so it keeps its markers');
    gate.release();
    await changing;
    await settle();
});

test('leaving a page aborts its request if no answer is in', async () => {
    gateBatch.hold();
    const before = aborted.length;
    await enter('/network');
    const pending = batches.at(-1);
    assert.ok(pending.charts.length > 0);
    await enter('/cpu');
    assert.equal(aborted.length, before + 1);
    assert.equal(aborted.at(-1), pending);
    gateBatch.release();
    await settle();
    // Entering it again asks again.
    const n = batches.length;
    await enter('/network');
    assert.equal(batches.length, n + 1);
    assert.ok(pf.get('/network', 'slow'));
});

test('the cgroups page is not asked about', async () => {
    const before = batches.length;
    await enter('/cgroups');
    assert.equal(batches.length, before);
});

test('clearing the viewer\'s caches forgets every verdict', async () => {
    await enter('/cpu');
    assert.ok(pf.pages.size > 0);
    app.clearViewerCaches();
    assert.equal(pf.pages.size, 0);
});
