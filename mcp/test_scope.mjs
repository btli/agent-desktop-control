// Exercise the actual pinned registry with fake targets only, including after upgrades.
import assert from 'node:assert/strict';
import { EventEmitter } from 'node:events';
import { mkdtempSync, rmSync, writeFileSync, unlinkSync } from 'node:fs';
import { pathToFileURL } from 'node:url';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const source = pathToFileURL(process.argv[2] + '/');
const { McpContext } = await import(new URL('McpContext.js', source));
const { McpPage } = await import(new URL('McpPage.js', source));
McpPage.prototype.init = async function () {};

const directory = mkdtempSync(join(tmpdir(), 'scope-'));
process.env.DESKTOP_PAGE_SCOPE = directory;

const targets = [];
function target(targetId, openerId) {
    const page = {
        type: () => 'page',
        subtype: () => '',
        browserContext: () => browser,
        url: () => 'https://example.org/',
        _getTargetInfo: () => ({targetId, openerId}),
    };
    targets.push(page);
    browser.emit('targetcreated', page);
    return page;
}

const browser = Object.assign(new EventEmitter(), {
    targets: () => targets,
    defaultBrowserContext: () => browser,
    browserContexts: () => [browser],
    newPage: async ({ background }) => {
        assert.ok(background);
        const page = target('mine');
        return {target: () => page};
    },
});
const context = McpContext.create(() => {}, {
    getBrowser: async () => browser, taskRunner: {createQueue: () => ({})},
    config: {resolved: {}},
});
const ids = () => context.getPages().map(page => page.targetId);
try {
    target('personal');
    target('app');
    await context.ensureBrowser();
    assert.deepEqual(ids(), []);
    const mine = await context.newPage(true);
    target('popup', 'mine');
    target('someone-else', 'personal');
    assert.deepEqual(ids(), ['mine', 'popup']);
    assert.equal(context.getPageById(mine.id), mine);
    const marker = join(directory, 'app-app');
    writeFileSync(marker, '');
    await context.createPagesSnapshot();
    const app = context.getPages().find(page => page.targetId === 'app');
    await assert.rejects(context.closePage(app.id), /Release the app/);
    unlinkSync(marker);
    assert.throws(() => context.getPageById(app.id), /released/);
    await context.createPagesSnapshot();
    assert.deepEqual(ids(), ['mine', 'popup']);
} finally {
    rmSync(directory, {recursive: true, force: true});
}
