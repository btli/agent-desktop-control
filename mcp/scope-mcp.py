"""Apply the desktop's page policy at the pinned MCP's registry boundary at image build."""

import sys
from pathlib import Path

source = Path(sys.argv[1]) / "McpContext.js"
code = source.read_text()


def hook(anchor, replacement):
    global code
    if code.count(anchor) != 1:
        raise SystemExit(f"Review Chrome DevTools MCP page scoping for {anchor!r}")
    code = code.replace(anchor, replacement)


hook(
    "#isPageTarget(target) {",
    """#isPageTarget(target) {
        if (!scope.visible(target)) return false;""",
)
hook(
    "const mcpPage = this.#createMcpPage(page.target());",
    """scope.remember(page.target());
        const mcpPage = this.#createMcpPage(page.target());""",
)
hook(
    "if (this.#mcpPages.size === 1) {",
    """if (!scope.temporary(page.targetId)) throw new Error('Release the app instead');
        if (this.#mcpPages.size === 1) {""",
)
hook(
    "const page = this.#findPageById(pageId);",
    """const page = this.#findPageById(pageId);
        if (page && !scope.visible(page.target)) throw new Error('Page released');""",
)
hook(
    "const page = this.#selectedPage;\n        if (!page) {",
    """const page = this.#selectedPage;
        if (!page || !scope.visible(page.target)) {""",
)
source.write_text("import * as scope from './scope-pages.mjs';\n" + code)
