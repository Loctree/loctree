import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import * as fs from 'node:fs';
import Module from 'node:module';
import * as os from 'node:os';
import * as path from 'node:path';
import test from 'node:test';
import type * as vscode from 'vscode';

const Uri = {
    file: (fsPath: string) => ({ fsPath } as vscode.Uri),
    joinPath: (root: vscode.Uri, ...parts: string[]) => Uri.file(path.join(root.fsPath, ...parts)),
};

type Handler = (message: unknown) => Promise<void>;
const commands = new Map<string, Handler>();
let receive: Handler;
let page: { rows: { path: string; line: number }[] };
const opened: string[] = [];
const externallyOpened: string[] = [];
const errors: string[] = [];
const lines: number[] = [];
const settings = new Map<string, unknown>();
const host = {
    commands: { registerCommand: (name: string, handler: Handler) => commands.set(name, handler) },
    env: { openExternal: async (uri: vscode.Uri) => externallyOpened.push(uri.fsPath) },
    ViewColumn: { Beside: 2 },
    TextEditorRevealType: { InCenter: 1 },
    Position: class { constructor(public line: number) {} },
    Selection: class {},
    Range: class { constructor(public start: vscode.Position) {} },
    window: {
        createWebviewPanel: () => ({
            onDidDispose() {},
            webview: {
                onDidReceiveMessage(handler: Handler) { receive = handler; },
                postMessage(message: typeof page) { page = message; },
            },
        }),
        showWarningMessage: (message: string) => { errors.push(message); },
        showErrorMessage: (message: string) => { errors.push(message); },
        showInformationMessage() {},
        showInputBox: async () => '(function_item) @fn',
        showTextDocument: async () => ({
            revealRange: (range: vscode.Range) => lines.push(range.start.line),
        }),
    },
    Uri,
    workspace: {
        getConfiguration: () => ({
            get: (key: string, fallback: unknown) => settings.get(key) ?? fallback,
            inspect: (key: string) => ({ defaultValue: 'warning', globalValue: settings.get(key) }),
        }),
        openTextDocument: async (uri: vscode.Uri) => opened.push(uri.fsPath),
        fs: { stat: (uri: vscode.Uri) => fs.promises.stat(uri.fsPath) },
    },
};

// Load the extension with the two editor-provided modules stubbed, as in downloader.test.
type Load = (request: string, parent: unknown, isMain: boolean) => unknown;
const loader = Module as unknown as { _load: Load };
const original = loader._load;
loader._load = function (request, parent, isMain) {
    if (request === 'vscode') return host;
    if (request === 'vscode-languageclient/node') return {
        TransportKind: { stdio: 0 },
        LanguageClient: class {
            constructor(_id: string, _name: string, _server: unknown, public clientOptions: unknown) {}
        },
    };
    return original.call(this, request, parent, isMain);
};
const { hasProjectSignal } = require('../src/extension') as typeof import('../src/extension');
const { registerCommands } = require('../src/commands') as typeof import('../src/commands');
const { createLanguageClient } = require('../src/client') as typeof import('../src/client');
loader._load = original;

test('startup recognizes legacy cache after a database miss', async (t) => {
    const fixture = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'loctree-startup-')));
    const root = path.join(fixture, 'project');
    const cache = path.join(fixture, 'cache');
    fs.mkdirSync(root);
    fs.mkdirSync(path.join(fixture, '.git'));
    const old = process.env.LOCT_CACHE_DIR;
    t.after(() => {
        if (old === undefined) delete process.env.LOCT_CACHE_DIR;
        else process.env.LOCT_CACHE_DIR = old;
        fs.rmSync(fixture, { recursive: true, force: true });
    });
    process.env.LOCT_CACHE_DIR = cache;
    const id = createHash('sha256').update(root).digest('hex').slice(0, 16);
    const signal = () => hasProjectSignal(Uri.file(root), root);
    assert.equal(await signal(), false);
    const checkout = path.join(cache, 'checkouts', id);
    fs.mkdirSync(checkout, { recursive: true });
    fs.writeFileSync(path.join(checkout, 'snapshot-v123.db-wal'), '');
    assert.equal(await signal(), false);
    for (const name of ['snapshot-v15.db', 'snapshot-v123.db']) {
        const db = path.join(checkout, name);
        fs.writeFileSync(db, '');
        assert.equal(await signal(), true);
        fs.unlinkSync(db);
    }
    const legacy = path.join(cache, 'projects', id, 'snapshot.json');
    fs.mkdirSync(path.dirname(legacy), { recursive: true });
    fs.writeFileSync(legacy, '{}');
    assert.equal(await signal(), true);
    fs.mkdirSync(path.join(root, 'custom'));
    fs.writeFileSync(path.join(root, 'custom', 'snapshot.json'), '{}');
    const messages: string[] = [];
    for (const refused of ['custom', path.join(root, 'custom'), cache + '/../cache']) {
        process.env.LOCT_CACHE_DIR = refused;
        assert.equal(await hasProjectSignal(Uri.file(root), root, (message) => messages.push(message)), false);
        assert.ok(messages.at(-1)?.includes(refused));
    }
});

test('opening a report uses only the workspace server reply', async (t) => {
    const fixture = fs.mkdtempSync(path.join(os.tmpdir(), 'loctree-report-'));
    t.after(() => fs.rmSync(fixture, { recursive: true, force: true }));
    const root = path.join(fixture, 'project');
    const localDir = path.join(root, '.loctree');
    fs.mkdirSync(localDir, { recursive: true });
    fs.writeFileSync(path.join(localDir, 'report.html'), '<h1>Project file</h1>');
    let reportPath: string | undefined;
    const gateway = {
        report: async () => ({ ok: reportPath !== undefined, report_path: reportPath }),
    };
    registerCommands(
        { subscriptions: [] } as unknown as vscode.ExtensionContext,
        { appendLine() {} } as unknown as vscode.OutputChannel,
        root, gateway as unknown as Parameters<typeof registerCommands>[3], () => {}
    );

    const openReport = commands.get('loctree.openReport')!;
    await openReport(undefined);
    assert.deepEqual(externallyOpened, []);

    reportPath = path.join(fixture, 'cache', 'report.html');
    await openReport(undefined);
    assert.deepEqual(externallyOpened, [reportPath]);
});

test('a server without the report command gets a plain request to update', async () => {
    const refusal = 'loctree-lsp does not handle executeCommand `loctree.openReport`';
    const gateway = {
        report: async () => { throw Object.assign(new Error(refusal), { code: -32602 }); },
    };
    registerCommands(
        { subscriptions: [] } as unknown as vscode.ExtensionContext,
        { appendLine() {} } as unknown as vscode.OutputChannel,
        process.cwd(), gateway as unknown as Parameters<typeof registerCommands>[3], () => {}
    );
    errors.length = 0;
    await commands.get('loctree.openReport')!(undefined);
    assert.equal(errors.length, 1);
    assert.doesNotMatch(errors[0], /executeCommand/);
    assert.match(errors[0], /update|version/i);
});

test('a report from another version asks for matching CLI and server versions', async () => {
    const gateway = {
        report: async () => ({ ok: false, reason: 'version_mismatch' }),
    };
    registerCommands(
        { subscriptions: [] } as unknown as vscode.ExtensionContext,
        { appendLine() {} } as unknown as vscode.OutputChannel,
        process.cwd(), gateway as unknown as Parameters<typeof registerCommands>[3], () => {}
    );
    errors.length = 0;
    await commands.get('loctree.openReport')!(undefined);
    assert.equal(errors.length, 1);
    assert.match(errors[0], /another version/);
    assert.match(errors[0], /Update `loct` and the Loctree server/);
});

test('impact, slice and paged AST rows navigate within the requesting workspace', async (t) => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'loctree-navigation-'));
    t.after(() => fs.rmSync(root, { recursive: true, force: true }));
    const file = path.join(root, 'src', 'target.rs');
    fs.mkdirSync(path.dirname(file));
    fs.writeFileSync(file, 'fn target() {}');
    const row = { path: 'src/target.rs', line: 3 };
    const gateway = {
        impact: async () => [row],
        slice: async () => [row],
        astQuery: async ({ offset }: { offset: number }) => [{ ...row, line: offset + 1 }],
    };
    registerCommands(
        { subscriptions: [] } as unknown as vscode.ExtensionContext,
        { appendLine() {} } as unknown as vscode.OutputChannel,
        root, gateway as unknown as Parameters<typeof registerCommands>[3], () => {}
    );
    for (const name of ['analyzeImpact', 'showSlice', 'astQuery']) {
        await commands.get('loctree.' + name)!(file);
        await receive({ type: 'open', ...page.rows[0] });
    }
    await receive({ type: 'page', offset: 100 });
    await receive({ type: 'open', ...page.rows[0] });
    await receive({ type: 'open', path: '../outside.rs' });
    await receive({ type: 'open', path: __filename });
    assert.deepEqual(opened, [file, file, file, file]);
    assert.deepEqual(lines, [2, 2, 0, 100]);
});

const properties = require('../../package.json').contributes.configuration.properties;

test('VS Code contributes per-code diagnostics and deprecates the old severity', () => {
    assert.deepEqual(properties['loctree.diagnostics.severity'].default, {});
    assert.equal(properties['loctree.diagnostics.highConfidenceOnly'].default, true);
    assert.match(properties['loctree.diagnosticSeverity'].deprecationMessage, /diagnostics.severity/);
});

test('initialization forwards diagnostic policy without overriding server defaults', () => {
    const options = () => createLanguageClient(
        {} as vscode.ExtensionContext, { appendLine() {} } as unknown as vscode.OutputChannel,
        'loctree-lsp', process.cwd()
    ).clientOptions.initializationOptions;
    assert.deepEqual(options().loctree.diagnostics, { severity: {}, highConfidenceOnly: true });
    settings.set('diagnosticSeverity', 'warning');
    assert.deepEqual(options().loctree.diagnostics.severity, { 'dead-export': 'warning' });
    settings.set('diagnostics.severity', { 'dead-export': 'hint', 'twin-export': 'error' });
    settings.set('diagnostics.highConfidenceOnly', false);
    settings.set('codeLens', true);
    assert.deepEqual(options(), {
        codeLens: true,
        loctree: { diagnostics: {
            severity: { 'dead-export': 'hint', 'twin-export': 'error' },
            highConfidenceOnly: false,
        } },
    });
});

test('VS Code retires the unused save toggle and keeps startup opt-in', () => {
    assert.equal('loctree.autoRefresh' in properties, false);
    assert.equal(properties['loctree.autoScanOnStartup'].default, false);
});
