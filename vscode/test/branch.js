// Branch changes: `-z` name-status parsing (renames and copies keep the old name for the diff's left side).
const assert = require('assert');
const { parseNameStatus: p } = require('../branchChanges.js');
assert.deepStrictEqual(p('M\0src/a.kt\0A\0b.kt\0R087\0old/c.kt\0new/c.kt\0D\0d.kt\0C100\0e.kt\0f.kt\0'), [
  { code: 'M', path: 'src/a.kt', old: 'src/a.kt' }, { code: 'A', path: 'b.kt', old: 'b.kt' },
  { code: 'R', path: 'new/c.kt', old: 'old/c.kt' }, { code: 'D', path: 'd.kt', old: 'd.kt' },
  { code: 'C', path: 'f.kt', old: 'e.kt' }]);
// names git would quote without -z: non-ASCII, a tab, a quote
assert.deepStrictEqual(p('M\0café.kt\0A\0a\tb "c".kt\0').map(f => f.path), ['café.kt', 'a\tb "c".kt']);
assert.deepStrictEqual(p(''), []);
assert.deepStrictEqual(p(null), []);
console.log('branch changes: ok');

// The view and its diff provider against a real repository, with a fake vscode.
const Module = require('module');
const cp = require('child_process');
const fs = require('fs');
const os = require('os');
const path = require('path');
const repo = fs.mkdtempSync(path.join(os.tmpdir(), 'droid-lite-branch-'));
const git = (...a) => cp.execFileSync('git', ['-c', 'user.email=t@t', '-c', 'user.name=t', '-c', 'commit.gpgsign=false', ...a], { cwd: repo });
git('init', '-q', '-b', 'main');
fs.writeFileSync(path.join(repo, 'a.kt'), 'base a\n');
git('add', '-A'); git('commit', '-qm', 'base');
git('checkout', '-qb', 'feature');
fs.writeFileSync(path.join(repo, 'a.kt'), 'new a\n');
fs.writeFileSync(path.join(repo, 'b.kt'), 'b\n');
git('add', '-A'); git('commit', '-qm', 'change');
let tree, content;
const uri = (o) => ({ scheme: o.scheme || 'file', path: o.path, query: o.query || '' });
const fake = {
  workspace: { workspaceFolders: [{ uri: { fsPath: repo } }], registerTextDocumentContentProvider: (s, p) => { content = p; return {}; } },
  window: { createTreeView: (id, o) => { tree = o.treeDataProvider; return { dispose() {} }; }, onDidChangeWindowState: () => ({}) },
  commands: { registerCommand: () => ({}) },
  EventEmitter: class { constructor() { this.event = () => ({}); } fire() {} },
  TreeItem: class { constructor(label) { this.label = label; } },
  Uri: { from: uri, file: (p) => uri({ path: p }) },
};
const load = Module._load;
Module._load = (req, ...rest) => (req === 'vscode' ? fake : load(req, ...rest));
require('../branchChanges.js').register({ subscriptions: [] });
(async () => {
  const items = await tree.getChildren();
  assert.deepStrictEqual(items.map(i => i.label), ['a.kt', 'b.kt']); // no gh, no origin: falls back to main
  const [leftA] = items[0].command.arguments;
  assert.strictEqual(await content.provideTextDocumentContent(leftA), 'base a\n');
  const [leftB] = items[1].command.arguments;
  assert.strictEqual(await content.provideTextDocumentContent(leftB), ''); // added: no base side
  const again = await tree.getChildren(); // a refresh keeps the same ids
  assert.strictEqual(again[0].command.arguments[0].query, leftA.query);
  const stale = '(Open this diff again from the Branch changes view.)';
  assert.strictEqual(await content.provideTextDocumentContent({ ...leftA, path: '/b.kt' }), stale); // id of another file
  assert.strictEqual(await content.provideTextDocumentContent({ ...leftA, query: 'old-0' }), stale); // from an earlier activation
  fs.rmSync(repo, { recursive: true, force: true });
  console.log('branch changes view: ok');
})().catch(e => { console.error(e); process.exit(1); });
