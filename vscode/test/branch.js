// Branch changes: `git diff --raw -z` parsing, remotes, decoding, then the view against a real repository.
const assert = require('assert');
const { parseRaw, pickRemotes, decode, env, commitOf } = require('../branchChanges.js');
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
  + 'ghe\tssh://git@git.corp.example:22/team/app.git (fetch)\nslash\thttps://gitlab.example/team/app.git/ (fetch)\n';
assert.deepStrictEqual(pickRemotes(remotes, 'github.com', 'team/app'), ['upstream']);
assert.deepStrictEqual(pickRemotes(remotes, 'github.com', 'me/app'), ['origin']);
assert.deepStrictEqual(pickRemotes(remotes, 'git.corp.example', 'team/app'), ['ghe']);
assert.deepStrictEqual(pickRemotes(remotes, 'gitlab.com', 'team/app'), []);
assert.deepStrictEqual(pickRemotes(remotes, 'gitlab.example', 'team/app'), ['slash']); // .git/ at the end
assert.deepStrictEqual(pickRemotes(remotes + 'mirror\thttps://github.com/team/app (fetch)\n', 'github.com', 'team/app'), ['upstream', 'mirror']);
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
Object.assign(process.env, { GIT_CONFIG_COUNT: '1', GIT_CONFIG_KEY_0: 'core.worktree', GIT_CONFIG_VALUE_0: os.tmpdir(), GIT_DEFAULT_HASH: 'sha256' });
assert.ok(!Object.keys(env()).some(k => k.startsWith('GIT_') && !/SSH|ASKPASS|TERMINAL_PROMPT/.test(k)));
const repo = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'droid-lite-branch-')));
// no hooks (a developer's global commit hook must not stop the fixture), no inherited repository
const git = (...a) => cp.execFileSync('git', ['-c', 'user.email=t@t', '-c', 'user.name=t', '-c', 'commit.gpgsign=false', '-c', 'tag.gpgsign=false',
  '-c', 'core.hooksPath=/dev/null', '-c', 'core.excludesFile=/dev/null', ...a], { cwd: repo, env: env() }).toString();
git('init', '-q', '-b', 'main', '--object-format=sha1');
git('config', 'diff.ignoreSubmodules', 'all'); // a user setting that must not hide the submodule change
assert.strictEqual(git('rev-parse', '--show-toplevel').trim(), repo); // writes go only to the fixture
fs.writeFileSync(path.join(repo, 'a.kt'), 'base a\n');
fs.writeFileSync(path.join(repo, 'one.txt'), '1\n');
fs.writeFileSync(path.join(repo, 'two.txt'), '2\n');
fs.writeFileSync(path.join(repo, 'gradlew'), 'run\n');
fs.writeFileSync(path.join(repo, 'blob.bin'), Buffer.from([0x80]));
fs.symlinkSync('one.txt', path.join(repo, 'link'));
git('add', '-A');
git('update-index', '--add', '--cacheinfo', `160000,${A},sub`); // a submodule entry
git('commit', '-qm', 'base');
git('checkout', '-qb', 'feature');
fs.writeFileSync(path.join(repo, 'a.kt'), 'new a\n');
fs.writeFileSync(path.join(repo, 'b.kt'), 'b\n');
fs.chmodSync(path.join(repo, 'gradlew'), 0o755);
fs.writeFileSync(path.join(repo, 'blob.bin'), Buffer.from([0x81]));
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
let ghPr = null; // when set, gh answers with this pull request
let ghErr = 'no pull requests found for branch "feature"';
const execFile = cp.execFile;
cp.execFile = (cmd, args, opts, cb) => {
  if (cmd !== 'gh') return execFile(cmd, args, opts, cb);
  ghCalls++;
  const answer = () => (ghPr ? cb(null, ghPr, '') : cb(Object.assign(new Error('exit 1'), { code: 1 }), '', ghErr));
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
  assert.deepStrictEqual(Object.keys(by).sort(), ['a.kt', 'b.kt', 'blob.bin', 'gradlew', 'link', 'sub']); // no PR: main, not the tag
  assert.strictEqual(view.description, '6 files vs main');
  assert.ok(by['gradlew'][2].endsWith('mode 100644 -> 100755)'), by['gradlew'][2]);
  const [b0, b1] = [await text(by['blob.bin'][0]), await text(by['blob.bin'][1])];
  assert.ok(b0.startsWith('(Binary') && b0 !== b1, 'two binary versions must not look the same');
  assert.strictEqual(await text(by['a.kt'][0]), 'base a\n');
  assert.strictEqual(await text(by['a.kt'][1]), 'new a\n'); // committed, not the edit on disk
  assert.strictEqual(await text(by['b.kt'][0]), ''); // added: no base side
  assert.strictEqual(await text(by['link'][0]), 'one.txt'); // a symlink: its target name, never the target file
  assert.strictEqual(await text(by['link'][1]), 'two.txt');
  assert.strictEqual(await text(by['sub'][1]), `Subproject commit ${B}\n`);
  // the base moves (a fetch): the next load uses its new commit without Refresh
  git('update-ref', 'refs/heads/main', 'feature');
  assert.strictEqual((await tree.getChildren())[0].label, 'No changes since main');
  git('update-ref', 'refs/heads/main', 'feature~1');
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
  // a PR whose base is not fetched here: the default branch, and the header names the ref to fetch
  ghPr = 'release https://github.com/team/app/pull/7\n';
  commands['droidLite.refreshBranchChanges']();
  await tree.getChildren();
  assert.strictEqual(view.description, '6 files vs main (fetch release from github.com/team/app for the PR base)');
  // two remotes for the PR's repository: the base is taken from the one that has it
  git('remote', 'add', 'origin', 'https://github.com/team/app.git');
  git('remote', 'add', 'upstream', 'git@github.com:team/app.git');
  git('update-ref', 'refs/remotes/upstream/release', git('rev-parse', 'main').trim());
  commands['droidLite.refreshBranchChanges']();
  await tree.getChildren();
  assert.strictEqual(view.description, '6 files vs upstream/release');
  ghPr = 'release https://github.com:8443/team/app/pull/7\n'; // a host with a port still finds the remote
  commands['droidLite.refreshBranchChanges']();
  await tree.getChildren();
  assert.strictEqual(view.description, '6 files vs upstream/release');
  ghPr = null;
  // not a GitHub repository: the default branch; GitHub unreachable: a retry note
  ghErr = 'none of the git remotes configured for this repository point to a known GitHub host';
  commands['droidLite.refreshBranchChanges']();
  assert.strictEqual((await tree.getChildren()).length, 6);
  ghErr = 'HTTP 401: Bad credentials (https://api.github.com/graphql)'; // an expired token: never stuck
  commands['droidLite.refreshBranchChanges']();
  assert.strictEqual((await tree.getChildren()).length, 6);
  assert.strictEqual(view.description, '6 files vs main (gh failed: HTTP 401: Bad credentials (https://api.github.com/graphql); press Refresh to retry)');
  ghErr = 'no pull requests found for branch "feature"';
  // a branch switch finds the base again (the new branch can have another pull request)
  commands['droidLite.refreshBranchChanges']();
  await tree.getChildren();
  const calls = ghCalls;
  git('checkout', '-qb', 'hotfix');
  await tree.getChildren();
  assert.strictEqual(ghCalls, calls + 1, 'a new branch must look up its own base');
  git('checkout', '-qf', '--detach', 'feature');
  await tree.getChildren();
  git('checkout', '-qf', '--detach', 'main');
  const detached = ghCalls;
  await tree.getChildren();
  assert.strictEqual(ghCalls, detached + 1, 'another detached checkout must look up its own base');
  git('checkout', '-qf', 'hotfix');
  // a ref that exists but is no commit is a failure, not a missing ref; a missing ref is null
  git('update-ref', 'refs/remotes/origin/odd', git('rev-parse', 'HEAD:a.kt').trim());
  assert.strictEqual(await commitOf('refs/remotes/origin/odd', repo), undefined);
  assert.strictEqual(await commitOf('refs/remotes/origin/none', repo), null);
  fs.rmSync(repo, { recursive: true, force: true });
  console.log('branch changes view: ok');
})().catch(e => { console.error(e); process.exit(1); });
