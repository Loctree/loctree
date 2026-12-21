/**
 * Slice, impact, and AST query results.
 *
 * Paths are data, not HTML. The webview script reads them from dataset
 * attributes that the page itself created, and posts them back as JSON.
 */

import * as crypto from 'crypto';
import * as vscode from 'vscode';

export interface ExplorerRow {
    path: string;
    line: number;
    label: string;
}

export interface ExplorerPage {
    rows: ExplorerRow[];
    total?: number;
    offset: number;
    truncated?: boolean;
}

export async function showExplorer(
    title: string,
    first: ExplorerPage,
    onOpen: (filePath: string, line: number) => Promise<void>,
    onPage?: (offset: number) => Promise<ExplorerPage>
): Promise<void> {
    const panel = vscode.window.createWebviewPanel(
        'loctreeExplorer',
        title,
        vscode.ViewColumn.Beside,
        { enableScripts: true, localResourceRoots: [] }
    );
    const nonce = crypto.randomBytes(16).toString('hex');
    panel.webview.html = pageHtml(nonce, escapeText(title));
    const disposable = panel.webview.onDidReceiveMessage(async (message: unknown) => {
        if (!message || typeof message !== 'object') {
            return;
        }
        const body = message as { type?: string; path?: string; line?: number; offset?: number };
        if (body.type === 'open' && typeof body.path === 'string' && body.path.length > 0) {
            const line = Number.isFinite(body.line) ? Math.max(1, Number(body.line)) : 1;
            await onOpen(body.path, line);
            return;
        }
        if (body.type === 'page' && onPage && Number.isFinite(body.offset)) {
            const next = await onPage(Math.max(0, Number(body.offset)));
            panel.webview.postMessage({ type: 'rows', ...next });
        }
    });
    panel.onDidDispose(() => disposable.dispose());
    panel.webview.postMessage({ type: 'rows', ...first });
}

export function rowsFromPayload(value: unknown, fallbackPath?: string): ExplorerRow[] {
    const rows: ExplorerRow[] = [];
    const seen = new Set<string>();
    const visit = (node: unknown): void => {
        if (!node || typeof node !== 'object') {
            return;
        }
        if (Array.isArray(node)) {
            node.forEach(visit);
            return;
        }
        const record = node as Record<string, unknown>;
        const path = typeof record.path === 'string'
            ? record.path
            : typeof record.file === 'string'
                ? record.file
                : undefined;
        const line = typeof record.line === 'number' ? record.line : 1;
        if (path) {
            const key = `${path}:${line}`;
            if (!seen.has(key)) {
                seen.add(key);
                const label = typeof record.capture_name === 'string'
                    ? `${path}:${line} ${record.capture_name}`
                    : `${path}:${line}`;
                rows.push({ path, line, label });
            }
        }
        Object.values(record).forEach(visit);
    };
    visit(value);
    if (rows.length === 0 && fallbackPath) {
        rows.push({ path: fallbackPath, line: 1, label: fallbackPath });
    }
    return rows;
}

function escapeText(value: string): string {
    return value
        .replace(/&/g, '&amp;')
        .replace(/</g, '&lt;')
        .replace(/>/g, '&gt;')
        .replace(/"/g, '&quot;');
}

function pageHtml(nonce: string, title: string): string {
    return `<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'nonce-${nonce}'; script-src 'nonce-${nonce}';">
<title>${title}</title>
<style nonce="${nonce}">
body { font: 13px/1.45 sans-serif; margin: 0; padding: 12px 16px; }
h1 { font-size: 15px; font-weight: 600; margin: 0 0 8px; }
button.row, button.page { display: block; width: 100%; text-align: left; margin: 0 0 4px; padding: 6px 8px; }
#pager { display: flex; gap: 8px; margin-top: 12px; }
#meta { opacity: 0.75; margin-bottom: 8px; }
</style>
</head>
<body>
<h1>${title}</h1>
<div id="meta"></div>
<div id="rows"></div>
<div id="pager">
<button class="page" id="prev" type="button">Previous</button>
<button class="page" id="next" type="button">Next</button>
</div>
<script nonce="${nonce}">
const vscode = acquireVsCodeApi();
let offset = 0;
const rows = document.getElementById('rows');
const meta = document.getElementById('meta');
function render(page) {
  offset = Number(page.offset) || 0;
  rows.textContent = '';
  const list = Array.isArray(page.rows) ? page.rows : [];
  for (const row of list) {
    const button = document.createElement('button');
    button.className = 'row';
    button.type = 'button';
    button.textContent = String(row.label || row.path || '');
    button.dataset.path = String(row.path || '');
    button.dataset.line = String(row.line || 1);
    button.addEventListener('click', () => {
      vscode.postMessage({
        type: 'open',
        path: button.dataset.path,
        line: Number(button.dataset.line)
      });
    });
    rows.appendChild(button);
  }
  const total = page.total == null ? list.length : page.total;
  meta.textContent = total + ' match' + (total === 1 ? '' : 'es') +
    (page.truncated ? ' (truncated)' : '') + ' · offset ' + offset;
}
document.getElementById('prev').addEventListener('click', () => {
  vscode.postMessage({ type: 'page', offset: Math.max(0, offset - 100) });
});
document.getElementById('next').addEventListener('click', () => {
  vscode.postMessage({ type: 'page', offset: offset + 100 });
});
window.addEventListener('message', (event) => {
  if (event.data && event.data.type === 'rows') render(event.data);
});
</script>
</body>
</html>`;
}
