// A zoom made right after Reset is kept. Reset clears a chart's own zoom
// (resetAll), which must not arm the drill-down debounce: its refetch, 300
// ms later, would apply the whole recording over the zoom made meanwhile.
// Its own file: a node or GPU change, or clearViewerCaches, clears
// chartsState's zoom subscribers, the drill-down's among them.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { parseViewState } from '../src/viewer/assets/lib/ui/url_state.js';
import { app, batches, enter, render, markers, settle } from './support/fidelity_page.mjs';

app.initDashboard({});
const span = (b) => [b.start, b.end];
const linkRange = (href) => {
    const v = parseViewState(href.split('#')[0]);
    return [v.from, v.to];
};

test('a zoom made right after Reset is kept', async () => {
    const cpu = await enter('/cpu');
    render(cpu).topNav.attrs.onRangeChange({ start: 100, end: 200 });
    await settle();
    // A chart's own zoom (a drag not yet applied): Reset clears it, and
    // must not arm the drill-down debounce, whose refetch would undo the
    // zoom below.
    app.chartsState.setZoom({ start: 10, end: 50 }, { source: 'local', silent: true });
    render(cpu).topNav.attrs.onRangeReset();
    await settle();
    render(cpu).topNav.attrs.onRangeChange({ start: 300, end: 400 });
    await settle();
    // Past the debounce.
    await new Promise((r) => setTimeout(r, 400));
    await settle();
    assert.deepEqual(span(batches.at(-1)), [300, 400]);
    const found = markers(render(cpu).drawn);
    assert.equal(found.length, 2);
    assert.deepEqual(linkRange(found[0].attrs.href), [300, 400]);
});
