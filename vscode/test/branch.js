// Branch changes: `-z` name-status parsing (renames and copies keep the old name for the diff's left side).
const assert = require('assert');
const { parseNameStatus: p, pickRemote, decode } = require('../branchChanges.js');
assert.deepStrictEqual(p('M\0src/a.kt\0A\0b.kt\0R087\0old/c.kt\0new/c.kt\0D\0d.kt\0C100\0e.kt\0f.kt\0'), [
  { code: 'M', path: 'src/a.kt', old: 'src/a.kt' }, { code: 'A', path: 'b.kt', old: 'b.kt' },
  { code: 'R', path: 'new/c.kt', old: 'old/c.kt' }, { code: 'D', path: 'd.kt', old: 'd.kt' },
  { code: 'C', path: 'f.kt', old: 'e.kt' }]);
// names git would quote without -z: non-ASCII, a tab, a quote
assert.deepStrictEqual(p('M\0café.kt\0A\0a\tb "c".kt\0').map(f => f.path), ['café.kt', 'a\tb "c".kt']);
assert.deepStrictEqual(p(''), []);
assert.deepStrictEqual(p(null), []);
// a fork clone: the pull request's repository is `upstream`, not `origin`
const remotes = 'origin\tgit@github.com:me/app.git (fetch)\norigin\tgit@github.com:me/app.git (push)\n'
  + 'upstream\thttps://github.com/Team/App (fetch)\n';
assert.strictEqual(pickRemote(remotes, 'team/app'), 'upstream');
assert.strictEqual(pickRemote(remotes, 'me/app'), 'origin');
assert.strictEqual(pickRemote(remotes, 'other/app'), null);
assert.strictEqual(decode(Buffer.from([0xff, 0xfe, 0x68, 0, 0x69, 0])), 'hi');
assert.strictEqual(decode(Buffer.from([0xef, 0xbb, 0xbf, 0x68])), 'h');
console.log('branch changes: ok');

// The view and its diff provider against a real repository, with a fake vscode and a fake gh.
const Module = require('module');
const cp = require('child_process');
const fs = require('fs');
const os = require('os');
const path = require('path');
const repo = fs.mkdtempSync(path.join(os.tmpdir(), 'droid-lite-branch-'));
// no hooks: a developer's global commit hook must not stop the fixture
const git = (...a) => cp.execFileSync('git', ['-c', 'user.email=t@t', '-c', 'user.name=t', '-c', 'commit.gpgsign=false',
  '-c', 'core.hooksPath=/dev/null', ...a], { cwd: repo });
git('init', '-q', '-b', 'main');
fs.writeFileSync(path.join(repo, 'a.kt'), 'base a\n');
fs.writeFileSync(path.join(repo, 'gone.kt'), 'base gone\n');
fs.writeFileSync(path.join(repo, 'one.txt'), '1\n');
fs.writeFileSync(path.join(repo, 'two.txt'), '2\n');
fs.symlinkSync('one.txt', path.join(repo, 'link'));
git('add', '-A'); git('commit', '-qm', 'base');
git('checkout', '-qb', 'feature');
fs.writeFileSync(path.join(repo, 'a.kt'), 'new a\n');
fs.writeFileSync(path.join(repo, 'b.kt'), 'b\n');
fs.writeFileSync(path.join(repo, 'gone.kt'), 'branch gone\n');
fs.unlinkSync(path.join(repo, 'link'));
fs.symlinkSync('two.txt', path.join(repo, 'link'));
git('add', '-A'); git('commit', '-qm', 'change');
fs.unlinkSync(path.join(repo, 'gone.kt')); // listed, but deleted on disk (not committed)

// gh: "no pull request" unless a test holds it
let ghCalls = 0;
let holdGh = null;
const execFile = cp.execFile;
cp.execFile = (cmd, args, opts, cb) => {
  if (cmd !== 'gh') return execFile(cmd, args, opts, cb);
  ghCalls++;
  const answer = () => cb(Object.assign(new Error('exit 1'), { code: 1 }), '', 'no pull requests found for branch "feature"');
  if (holdGh) holdGh.push(answer); else setImmediate(answer);
};

let tree, content;
const commands = {};
const uri = (o) => ({ scheme: o.scheme || 'file', path: o.path, query: o.query || '' });
const fake = {
  workspace: { workspaceFolders: [{ uri: { fsPath: repo } }], registerTextDocumentContentProvider: (s, pr) => { content = pr; return {}; } },
  window: { createTreeView: (id, o) => { tree = o.treeDataProvider; return { dispose() {} }; }, onDidChangeWindowState: () => ({}) },
  commands: { registerCommand: (id, f) => { commands[id] = f; return {}; } },
  EventEmitter: class { constructor() { this.event = () => ({}); } fire() {} },
  TreeItem: class { constructor(label) { this.label = label; } },
  Uri: { from: uri, file: (p) => uri({ path: p }) },
};
const load = Module._load;
Module._load = (req, ...rest) => (req === 'vscode' ? fake : load(req, ...rest));
require('../branchChanges.js').register({ subscriptions: [] });
const text = (u) => content.provideTextDocumentContent(u);
(async () => {
  const items = await tree.getChildren();
  const by = Object.fromEntries(items.map(i => [i.label, i.command.arguments]));
  assert.deepStrictEqual(Object.keys(by).sort(), ['a.kt', 'b.kt', 'gone.kt', 'link']); // no PR: falls back to main
  assert.strictEqual(await text(by['a.kt'][0]), 'base a\n');
  assert.strictEqual(by['a.kt'][1].scheme, 'file'); // a regular file: the disk side, with live edits
  assert.strictEqual(await text(by['b.kt'][0]), ''); // added: no base side
  assert.strictEqual(await text(by['gone.kt'][1]), 'branch gone\n'); // gone from disk: the branch's version
  assert.strictEqual(await text(by['link'][0]), 'one.txt'); // a symlink: its target name on both sides
  assert.strictEqual(await text(by['link'][1]), 'two.txt');
  const again = await tree.getChildren(); // a refresh keeps the same ids
  assert.strictEqual(again[0].command.arguments[0].query, items[0].command.arguments[0].query);
  const stale = '(Open this diff again from the Branch changes view.)';
  const leftA = by['a.kt'][0];
  assert.strictEqual(await text({ ...leftA, path: '/b.kt' }), stale); // id of another file
  assert.strictEqual(await text({ ...leftA, query: 'old-0' }), stale); // from an earlier activation

  // Refresh while a lookup is still running: that lookup's answer is not kept
  commands['droidLite.refreshBranchChanges']();
  holdGh = [];
  const pending = tree.getChildren();
  while (!holdGh.length) await new Promise(r => setImmediate(r));
  commands['droidLite.refreshBranchChanges']();
  holdGh.splice(0).forEach(a => a());
  holdGh = null;
  await pending;
  const before = ghCalls;
  await tree.getChildren();
  assert.strictEqual(ghCalls, before + 1, 'a lookup from before Refresh must not fill the cache');
  fs.rmSync(repo, { recursive: true, force: true });
  console.log('branch changes view: ok');
})().catch(e => { console.error(e); process.exit(1); });
