// Hook the pinned MCP's page registry, before page IDs, snapshots and tool results
// are exposed. A separate stdio process owns each directory.
import { existsSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

function marker(kind, id) {
    if (!/^[a-zA-Z0-9_-]+$/.test(id) || typeof id !== 'string') {
        throw new Error('Invalid Chrome target ID');
    }
    return join(process.env.DESKTOP_PAGE_SCOPE, kind + '-' + id);
}

export function remember(target) {
    writeFileSync(marker('owned', target._getTargetInfo().targetId), '');
}

export function temporary(id) {
    return existsSync(marker('owned', id));
}

export function visible(target) {
    if (target.type() !== 'page') return false;
    const {targetId, openerId} = target._getTargetInfo();
    if (temporary(targetId) || existsSync(marker('app', targetId))) return true;
    // Only inherit popups from temporary pages. An app's login popup may be personal.
    if (!openerId || !temporary(openerId)) return false;
    remember(target);
    return true;
}
