// Branch changes: `git diff --raw -z` parsing, remotes, decoding, then the view against a real repository.
const assert = require('assert');
const { parseRaw, pickRemote, decode, env } = require('../branchChanges.js');
const A = 'a'.repeat(40), B = 'b'.repeat(40), Z = '0'.repeat(40);
const raw = s => Buffer.from(s.replace(/\|/g, '\0'), 'utf8');
const files = parseRaw(raw(`:100644 100644 ${A} ${B} M|src/a.kt|:000000 100644 ${Z} ${B} A|b.kt|`
  + `:100644 100644 ${A} ${B} R087|old/c.kt|new/c.kt|:160000 160000 ${A} ${B} M|sub|:100644 000000 ${A} ${Z} D|café "q"\t.kt|`));
assert.deepStrictEqual(files.map(f => [f.code, f.old, f.path, f.oldMode, f.newSha === B || f.newSha === Z]), [
  ['M', 'src/a.kt', 'src/a.kt', '100644', true], ['A', 'b.kt', 'b.kt', '000000', true],
  ['R', 'old/c.kt', 'new/c.kt', '100644', true], ['M', 'sub', 'sub', '160000', true],
  ['D', 'café "q"\t.kt', 'café "q"\t.kt', '100644', true]]);
assert.ok(!files.some(f => f.bad));
// a name that is not UTF-8 is marked, never decoded into another file's name
const bad = parseRaw(Buffer.concat([raw(`:100644 100644 ${A} ${B} M|x`), Buffer.from([0xff]), Buffer.from([0])]));
assert.strictEqual(bad[0].bad, true);
assert.deepStrictEqual(parseRaw(Buffer.alloc(0)), []);
// a fork clone: only fetch URLs count, with their host
const remotes = 'origin\tgit@github.com:me/app.git (fetch)\norigin\thttps://github.com/team/app (push)\n'
  + 'upstream\thttps://github.com/Team/App (fetch)\nupstream\thttps://github.com/Team/App (push)\n'
  + 'ghe\tssh://git@git.corp.example:22/team/app.git (fetch)\n';
assert.strictEqual(pickRemote(remotes, 'github.com', 'team/app'), 'upstream');
assert.strictEqual(pickRemote(remotes, 'github.com', 'me/app'), 'origin');
assert.strictEqual(pickRemote(remotes, 'git.corp.example', 'team/app'), 'ghe');
assert.strictEqual(pickRemote(remotes, 'gitlab.com', 'team/app'), null);
assert.strictEqual(decode(Buffer.from([0xff, 0xfe, 0x68, 0, 0x69, 0])), 'hi');
assert.strictEqual(decode(Buffer.from([0xfe, 0xff, 0, 0x68, 0])), 'h'); // odd length: the last byte is dropped
assert.strictEqual(decode(Buffer.from([0xef, 0xbb, 0xbf, 0x68])), 'h');
console.log('branch changes: ok');

const Module = require('module');
const cp = require('child_process');
const fs = require('fs');
const os = require('os');
const path = require('path');
// A GIT_DIR left in the environment must not send the view (or this fixture) to another repository.
process.env.GIT_DIR = path.join(os.tmpdir(), 'droid-lite-no-such-repo');
assert.ok(!('GIT_DIR' in env()));
const repo = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'droid-lite-branch-')));
// no hooks (a developer's global commit hook must not stop the fixture), no inherited repository
const git = (...a) => cp.execFileSync('git', ['-c', 'user.email=t@t', '-c', 'user.name=t', '-c', 'commit.gpgsign=false', '-c', 'tag.gpgsign=false',
  '-c', 'core.hooksPath=/dev/null', ...a], { cwd: repo, env: env() }).toString();
git('init', '-q', '-b', 'main');
assert.strictEqual(git('rev-parse', '--show-toplevel').trim(), repo); // writes go only to the fixture
fs.writeFileSync(path.join(repo, 'a.kt'), 'base a\n');
fs.writeFileSync(path.join(repo, 'one.txt'), '1\n');
fs.writeFileSync(path.join(repo, 'two.txt'), '2\n');
fs.symlinkSync('one.txt', path.join(repo, 'link'));
git('add', '-A');
git('update-index', '--add', '--cacheinfo', `160000,${A},sub`); // a submodule entry
git('commit', '-qm', 'base');
git('checkout', '-qb', 'feature');
fs.writeFileSync(path.join(repo, 'a.kt'), 'new a\n');
fs.writeFileSync(path.join(repo, 'b.kt'), 'b\n');
fs.unlinkSync(path.join(repo, 'link'));
fs.symlinkSync('two.txt', path.join(repo, 'link'));
git('add', '-A');
git('update-index', '--add', '--cacheinfo', `160000,${B},sub`);
git('commit', '-qm', 'change');
fs.writeFileSync(path.join(repo, 'a.kt'), 'edited, not committed\n'); // the view shows committed versions
git('tag', 'origin/main', 'HEAD'); // a tag with a branch-like name must not stand in for the base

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

let tree, content, view;
const commands = {};
const uri = (o) => ({ scheme: o.scheme || 'file', path: o.path, query: o.query || '' });
const fake = {
  workspace: { workspaceFolders: [{ uri: { fsPath: repo } }], registerTextDocumentContentProvider: (s, pr) => { content = pr; return {}; } },
  window: { createTreeView: (id, o) => { tree = o.treeDataProvider; view = { dispose() {} }; return view; }, onDidChangeWindowState: () => ({}) },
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
  assert.deepStrictEqual(Object.keys(by).sort(), ['a.kt', 'b.kt', 'link', 'sub']); // no PR: the main branch, not the tag
  assert.strictEqual(view.description, '4 files vs main');
  assert.strictEqual(await text(by['a.kt'][0]), 'base a\n');
  assert.strictEqual(await text(by['a.kt'][1]), 'new a\n'); // committed, not the edit on disk
  assert.strictEqual(await text(by['b.kt'][0]), ''); // added: no base side
  assert.strictEqual(await text(by['link'][0]), 'one.txt'); // a symlink: its target name, never the target file
  assert.strictEqual(await text(by['link'][1]), 'two.txt');
  assert.strictEqual(await text(by['sub'][1]), `Subproject commit ${B}\n`);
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
