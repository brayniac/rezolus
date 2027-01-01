// The display budget is a function of the window's width alone: a page
// opened by a link (nothing laid out yet), the same page reached from
// another (a chart cell laid out, perhaps a full-width one) and the
// expanded chart a fidelity marker opens all fetch at one budget, so the
// marker and the expanded chart's Fidelity panel judge the same fetch.
import { test } from 'node:test';
import assert from 'node:assert/strict';

let cell = null;
globalThis.window = { innerWidth: 1100 };
globalThis.document = { querySelector: (sel) => (sel === '.chart-cell' ? cell : null) };

const { pixelBudget, chartCellWidth } = await import('../src/viewer/assets/lib/data.js');

test('the budget is the same before and after a page is laid out', () => {
    for (const width of [390, 800, 1100, 1440, 1920]) {
        window.innerWidth = width;
        cell = null;
        const before = pixelBudget();
        // A laid-out page: a half-width cell, then a full-width one first.
        cell = { clientWidth: Math.round(chartCellWidth(width)) };
        assert.equal(pixelBudget(), before, `${width}px, half-width cell laid out`);
        cell = { clientWidth: width - 228 };
        assert.equal(pixelBudget(), before, `${width}px, full-width cell first`);
    }
});

test('the computed cell is the half-width cell the layout draws', () => {
    // Measured in Chrome on the server viewer (`.chart-cell` clientWidth of
    // a half-width chart on #/cpu).
    const measured = { 390: 366, 800: 572, 1100: 872, 1440: 590, 1920: 830 };
    for (const [width, px] of Object.entries(measured)) {
        assert.equal(chartCellWidth(Number(width)), px, `${width}px`);
    }
    window.innerWidth = 1440;
    assert.equal(pixelBudget(), 590);
    window.innerWidth = 390;
    assert.equal(pixelBudget(), 366);
});

test('a comparison fetches at a full-width cell\'s budget, the rest at a half-width one\'s', async () => {
    const { setFullWidthBudget } = await import('../src/viewer/assets/lib/data.js');
    window.innerWidth = 1440;
    // 1440 - 180 - 2 * 24 = 1212, clamped to 1200.
    assert.equal(chartCellWidth(1440, { full: true }), 1212);
    setFullWidthBudget(true);
    try {
        assert.equal(pixelBudget(), 1200, 'a comparison: 300 display points');
        window.innerWidth = 1100;
        assert.equal(pixelBudget(), 872, 'one column below 1200px: the same cell either way');
    } finally {
        setFullWidthBudget(false);
    }
    window.innerWidth = 1440;
    assert.equal(pixelBudget(), 590, 'outside a comparison: 148 display points');
});
